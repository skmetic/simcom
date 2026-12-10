//! Application state and input handling.

use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clap::ValueEnum;
use ratatui::crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind,
};
use serialport::SerialPort;

use crate::complete::{self, Completion, Vocabulary};
use crate::editor::LineEditor;
use crate::scrollback::{Attr, Line, Pos, Scrollback};
use crate::serial::PortSettings;

pub enum AppEvent {
    Term(Event),
    Data(Vec<u8>),
    Connected(Box<dyn SerialPort>),
    Disconnected(String),
}

/// What Enter sends.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Eol {
    Cr,
    Lf,
    Crlf,
}

impl Eol {
    pub fn bytes(self) -> &'static [u8] {
        match self {
            Eol::Cr => b"\r",
            Eol::Lf => b"\n",
            Eol::Crlf => b"\r\n",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Eol::Cr => "CR",
            Eol::Lf => "LF",
            Eol::Crlf => "CRLF",
        }
    }

    fn next(self) -> Self {
        match self {
            Eol::Cr => Eol::Lf,
            Eol::Lf => Eol::Crlf,
            Eol::Crlf => Eol::Cr,
        }
    }
}

/// What the Backspace key sends in character mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum BackspaceKey {
    /// 0x7f
    Del,
    /// 0x08
    Bs,
}

/// What Tab does in line mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum TabMode {
    /// Ask the device (send the partial command + TAB and read its answer);
    /// if it gives nothing, use words seen earlier.
    Device,
    /// Complete only from words seen earlier (no traffic to the device).
    Words,
    /// Send the typed text + TAB to the device, as a plain terminal would.
    Send,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Type a line in the input field, Enter sends it.
    Line,
    /// Every key goes straight to the device.
    Char,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptKind {
    Capture,
    Baud,
    Hex,
}

pub struct Prompt {
    pub kind: PromptKind,
    pub label: &'static str,
    pub editor: LineEditor,
}

pub struct Options {
    pub eol: Eol,
    pub backspace: BackspaceKey,
    pub echo: bool,
    pub timestamps: bool,
    pub char_mode: bool,
    pub mouse: bool,
    pub scrollback: usize,
    pub capture: Option<PathBuf>,
    pub tab: TabMode,
    pub words: Vec<String>,
}

/// A completion request sent to the device, waiting for its answer.
struct Query {
    /// The input (up to the cursor) when Tab was pressed.
    typed: String,
    /// What the device holds in its line buffer when the TAB arrives.
    sent: String,
    /// Where the completed word starts in the input, and the word itself.
    start: usize,
    word: String,
    reply: Vec<u8>,
    started: Instant,
    last_rx: Option<Instant>,
    /// TABs sent so far (a second one asks for the list of matches).
    tabs: u8,
}

/// After a query, the device's copy of the partial line is erased; its echo
/// of that is swallowed until the device goes quiet.
struct Cleanup {
    started: Instant,
    last_rx: Option<Instant>,
    received: Vec<u8>,
}

/// The device's answer is complete after this much silence...
const QUERY_QUIET: Duration = Duration::from_millis(150);
/// ...or after this long in total.
const QUERY_MAX: Duration = Duration::from_millis(1200);
/// Give up waiting if the device sends nothing at all.
const QUERY_NO_REPLY: Duration = Duration::from_millis(300);
const CLEANUP_QUIET: Duration = Duration::from_millis(120);
const CLEANUP_MAX: Duration = Duration::from_millis(600);

pub struct Capture {
    pub path: PathBuf,
    file: BufWriter<File>,
}

/// Rows scrolled per mouse wheel step.
const WHEEL_ROWS: usize = 3;

/// Width taken by the "[HH:MM:SS.mmm] " prefix.
pub const TIMESTAMP_WIDTH: usize = 15;

pub struct App {
    pub sb: Scrollback,
    /// Bottom row of the view while scrolled back; `None` follows new data.
    pub anchor: Option<Pos>,
    pub input: LineEditor,
    pub prompt: Option<Prompt>,
    pub mode: Mode,
    pub prefix: bool,
    pub show_help: bool,
    pub echo: bool,
    pub timestamps: bool,
    pub eol: Eol,
    pub backspace: BackspaceKey,
    pub mouse: bool,
    pub dtr: bool,
    pub rts: bool,
    pub settings: Arc<Mutex<PortSettings>>,
    writer: Option<Box<dyn SerialPort>>,
    pub disconnected: Option<String>,
    pub capture: Option<Capture>,
    flash: Option<(String, Instant)>,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    /// Size of the output area at the last draw.
    pub out_width: usize,
    pub out_height: usize,
    pub quit: bool,
    pub tab: TabMode,
    pub vocab: Vocabulary,
    /// The open completion list, if any.
    pub completion: Option<Completion>,
    /// Where the completion list came from ("device" or "words").
    pub completion_source: &'static str,
    query: Option<Query>,
    cleanup: Option<Cleanup>,
    /// Enter or Tab was pressed while the device was busy with a completion.
    submit_pending: bool,
    tab_pending: bool,
}

impl App {
    pub fn new(
        opts: &Options,
        settings: Arc<Mutex<PortSettings>>,
        writer: Box<dyn SerialPort>,
    ) -> Self {
        let mut app = App {
            sb: Scrollback::new(opts.scrollback),
            anchor: None,
            input: LineEditor::new(),
            prompt: None,
            mode: if opts.char_mode {
                Mode::Char
            } else {
                Mode::Line
            },
            prefix: false,
            show_help: false,
            echo: opts.echo,
            timestamps: opts.timestamps,
            eol: opts.eol,
            backspace: opts.backspace,
            mouse: opts.mouse,
            dtr: true,
            rts: true,
            settings,
            writer: Some(writer),
            disconnected: None,
            capture: None,
            flash: None,
            rx_bytes: 0,
            tx_bytes: 0,
            out_width: 80,
            out_height: 24,
            quit: false,
            tab: opts.tab,
            vocab: Vocabulary::new(),
            completion: None,
            completion_source: "",
            query: None,
            cleanup: None,
            submit_pending: false,
            tab_pending: false,
        };
        for w in &opts.words {
            app.vocab.add_word(w);
        }
        let desc = app.settings.lock().unwrap().to_string();
        app.sb.system(&format!(
            "*** slickom: connected to {desc}. Press Ctrl-A Z for help, Ctrl-A X to exit."
        ));
        if let Some(path) = &opts.capture {
            app.start_capture(path.clone());
        }
        app
    }

    // ----- events ---------------------------------------------------------

    pub fn handle(&mut self, ev: AppEvent) {
        match ev {
            AppEvent::Data(data) => {
                self.rx_bytes += data.len() as u64;
                let now = Instant::now();
                if let Some(q) = self.query.as_mut() {
                    q.reply.extend_from_slice(&data);
                    q.last_rx = Some(now);
                    return;
                }
                if let Some(c) = self.cleanup.as_mut() {
                    c.received.extend_from_slice(&data);
                    c.last_rx = Some(now);
                    return;
                }
                self.sb.feed(&data);
                self.process_completed();
            }
            AppEvent::Connected(writer) => {
                let mut writer = writer;
                let _ = writer.write_data_terminal_ready(self.dtr);
                let _ = writer.write_request_to_send(self.rts);
                self.writer = Some(writer);
                self.disconnected = None;
                let desc = self.settings.lock().unwrap().to_string();
                self.sb.system(&format!("*** reconnected to {desc}"));
            }
            AppEvent::Disconnected(err) => {
                self.writer = None;
                self.sb
                    .system(&format!("*** disconnected: {err} (retrying...)"));
                self.disconnected = Some(err);
            }
            AppEvent::Term(Event::Key(key)) if key.kind != KeyEventKind::Release => self.key(key),
            AppEvent::Term(Event::Paste(text)) => self.paste(&text),
            AppEvent::Term(Event::Mouse(m)) => self.mouse_event(m.kind),
            // Resize needs nothing: the next draw re-wraps the logical lines.
            AppEvent::Term(_) => {}
        }
    }

    /// The wheel scrolls the output (or moves through an open completion
    /// list). Never the input history: that stays on the Up/Down keys.
    fn mouse_event(&mut self, kind: MouseEventKind) {
        if self.show_help {
            return;
        }
        match (kind, self.completion.as_mut()) {
            (MouseEventKind::ScrollUp, Some(c)) => c.prev(),
            (MouseEventKind::ScrollDown, Some(c)) => c.next(),
            (MouseEventKind::ScrollUp, None) => self.scroll_up(WHEEL_ROWS),
            (MouseEventKind::ScrollDown, None) => self.scroll_down(WHEEL_ROWS),
            _ => {}
        }
    }

    /// Transient message shown in the status bar.
    pub fn flash(&mut self, msg: impl Into<String>) {
        self.flash = Some((msg.into(), Instant::now()));
    }

    pub fn flash_text(&self) -> Option<&str> {
        self.flash
            .as_ref()
            .filter(|(_, t)| t.elapsed() < Duration::from_secs(3))
            .map(|(m, _)| m.as_str())
    }

    fn key(&mut self, key: KeyEvent) {
        if self.show_help {
            self.show_help = false;
            return;
        }
        if self.prefix {
            self.prefix = false;
            self.command(key);
            return;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        if ctrl && matches!(key.code, KeyCode::Char('a') | KeyCode::Char('A')) {
            self.prefix = true;
            return;
        }

        // Scrolling works the same in every mode.
        let page = self.out_height.saturating_sub(1).max(1);
        match key.code {
            KeyCode::PageUp => return self.scroll_up(page),
            KeyCode::PageDown => return self.scroll_down(page),
            KeyCode::Up if shift => return self.scroll_up(1),
            KeyCode::Down if shift => return self.scroll_down(1),
            KeyCode::Home if shift => return self.scroll_top(),
            KeyCode::End if shift => return self.anchor = None,
            _ => {}
        }

        if self.prompt.is_some() {
            return self.prompt_key(key);
        }
        match self.mode {
            Mode::Line => self.line_key(key),
            Mode::Char => self.char_key(key),
        }
    }

    /// Ctrl-A <key> commands.
    fn command(&mut self, key: KeyEvent) {
        let KeyCode::Char(c) = key.code else {
            if key.code != KeyCode::Esc {
                self.flash("Unknown command (Ctrl-A Z for help)");
            }
            return;
        };
        match c.to_ascii_lowercase() {
            'x' | 'q' => self.quit = true,
            'z' | '?' | 'h' => self.show_help = true,
            'a' => {
                self.send(&[0x01]);
            }
            'c' => {
                self.sb.clear();
                self.anchor = None;
            }
            'e' => {
                self.echo = !self.echo;
                self.flash(format!("Local echo {}", on_off(self.echo)));
            }
            'm' => {
                self.mode = match self.mode {
                    Mode::Line => Mode::Char,
                    Mode::Char => Mode::Line,
                };
                self.anchor = None;
            }
            'n' => self.timestamps = !self.timestamps,
            't' => {
                self.eol = self.eol.next();
                self.flash(format!("Enter sends {}", self.eol.label()));
            }
            'o' => {
                self.mouse = !self.mouse;
                self.flash(if self.mouse {
                    "Mouse on: wheel scrolls output (hold Shift/Option to select text)"
                } else {
                    "Mouse off: terminal selects text; PgUp/PgDn scroll"
                });
            }
            'l' => {
                if let Some(cap) = self.capture.take() {
                    self.sb
                        .system(&format!("*** capture to {} stopped", cap.path.display()));
                } else {
                    let name = chrono::Local::now()
                        .format("slickom-%Y%m%d-%H%M%S.log")
                        .to_string();
                    self.open_prompt(PromptKind::Capture, "Capture to file", &name);
                }
            }
            'p' => {
                let baud = self.settings.lock().unwrap().baud;
                self.open_prompt(PromptKind::Baud, "Baud rate", &baud.to_string());
            }
            's' => self.open_prompt(PromptKind::Hex, "Send hex bytes", ""),
            'f' => self.send_break(),
            'd' => {
                self.dtr = !self.dtr;
                let r = self
                    .writer
                    .as_mut()
                    .map(|w| w.write_data_terminal_ready(self.dtr));
                self.flash_result(r, format!("DTR {}", on_off(self.dtr)));
            }
            'r' => {
                self.rts = !self.rts;
                let r = self
                    .writer
                    .as_mut()
                    .map(|w| w.write_request_to_send(self.rts));
                self.flash_result(r, format!("RTS {}", on_off(self.rts)));
            }
            _ => self.flash("Unknown command (Ctrl-A Z for help)"),
        }
    }

    fn flash_result(&mut self, r: Option<serialport::Result<()>>, ok: String) {
        match r {
            Some(Ok(())) => self.flash(ok),
            Some(Err(e)) => self.flash(format!("{ok} failed: {e}")),
            None => self.flash(format!("{ok} (applies when reconnected)")),
        }
    }

    fn line_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if let Some(c) = self.completion.as_mut() {
            match key.code {
                KeyCode::Up | KeyCode::BackTab => return c.prev(),
                KeyCode::Down => return c.next(),
                KeyCode::Char('p') if ctrl => return c.prev(),
                KeyCode::Char('n') if ctrl => return c.next(),
                KeyCode::Tab | KeyCode::Enter => return self.accept_completion(),
                KeyCode::Esc => {
                    self.completion = None;
                    return;
                }
                _ => {}
            }
        }
        self.line_edit_key(key);
        if self.completion.is_some() {
            self.refresh_completion();
        }
    }

    fn line_edit_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let e = &mut self.input;
        match key.code {
            KeyCode::Enter => self.submit(),
            KeyCode::Tab => self.tab(),
            KeyCode::Esc => {
                if !self.input.is_empty() {
                    self.input.clear();
                } else {
                    self.anchor = None;
                }
            }
            KeyCode::Backspace if alt || ctrl => e.delete_word_back(),
            KeyCode::Backspace => e.backspace(),
            KeyCode::Delete => e.delete(),
            KeyCode::Left if ctrl || alt => e.word_left(),
            KeyCode::Right if ctrl || alt => e.word_right(),
            KeyCode::Left => e.left(),
            KeyCode::Right => e.right(),
            KeyCode::Home => e.home(),
            KeyCode::End => e.end(),
            KeyCode::Up => e.history_prev(),
            KeyCode::Down => e.history_next(),
            KeyCode::Char(c) if ctrl => match c.to_ascii_lowercase() {
                'u' => e.kill_to_start(),
                'k' => e.kill_to_end(),
                'w' | 'h' => {
                    if c == 'h' {
                        e.backspace()
                    } else {
                        e.delete_word_back()
                    }
                }
                'e' => e.end(),
                'p' => e.history_prev(),
                'n' => e.history_next(),
                // Any other Ctrl key (Ctrl-C, Ctrl-D, Ctrl-Z, ...) goes to
                // the device straight away.
                c => {
                    if let Some(b) = ctrl_byte(c) {
                        self.send(&[b]);
                    }
                }
            },
            KeyCode::Char(c) if alt => {
                if c == 'b' {
                    e.word_left()
                } else if c == 'f' {
                    e.word_right()
                }
            }
            KeyCode::Char(c) => e.insert(c),
            _ => {}
        }
    }

    /// Send the input line. If it cannot be sent, it stays in the field.
    fn submit(&mut self) {
        if self.query.is_some() || self.cleanup.is_some() {
            // The device still holds a partial line from a Tab completion;
            // send once it has been erased.
            self.submit_pending = true;
            return;
        }
        self.completion = None;
        let text = self.input.text();
        let mut bytes = text.clone().into_bytes();
        bytes.extend_from_slice(self.eol.bytes());
        if self.send(&bytes) {
            self.input.take();
            self.vocab.add_text(&text);
            if self.echo {
                self.sb.echo(&text);
                self.sb.echo("\n");
            }
        }
        self.anchor = None;
    }

    // ----- completion -----------------------------------------------------

    fn tab(&mut self) {
        if self.query.is_some() || self.cleanup.is_some() {
            self.tab_pending = true; // run it when the previous one is done
            return;
        }
        let before = self.input.text_before_cursor();
        let chars: Vec<char> = before.chars().collect();
        let start = chars
            .iter()
            .rposition(|c| c.is_whitespace())
            .map_or(0, |i| i + 1);
        let word: String = chars[start..].iter().collect();
        match self.tab {
            TabMode::Send => {
                let mut bytes = self.input.text().into_bytes();
                bytes.push(b'\t');
                if self.send(&bytes) {
                    self.input.take();
                }
            }
            TabMode::Words => self.complete_from_words(start, &word),
            TabMode::Device => {
                if before.trim().is_empty() || self.writer.is_none() {
                    return self.complete_from_words(start, &word);
                }
                let mut bytes = before.clone().into_bytes();
                bytes.push(b'\t');
                if self.send(&bytes) {
                    self.query = Some(Query {
                        typed: before.clone(),
                        sent: before,
                        start,
                        word,
                        reply: Vec::new(),
                        started: Instant::now(),
                        last_rx: None,
                        tabs: 1,
                    });
                }
            }
        }
    }

    fn complete_from_words(&mut self, start: usize, word: &str) {
        let mut items = self.vocab.candidates(word);
        let mut start = start;
        // "/etc/pa" or "key=val": try the part after the last '/' or '='.
        if items.is_empty()
            && let Some(i) = word.rfind(['/', '='])
        {
            let part = &word[i + 1..];
            start += word[..=i].chars().count();
            items = self.vocab.candidates(part);
        }
        if items.is_empty() {
            self.flash(if word.is_empty() {
                "Type the start of a word, then Tab"
            } else {
                "No completions"
            });
            return;
        }
        self.open_completion(start, items, "words");
    }

    /// Show `items` for the word starting at `start`: extend the word to
    /// their common prefix, take a single match at once, else open the list.
    fn open_completion(&mut self, start: usize, items: Vec<String>, source: &'static str) {
        let word: String = self
            .input
            .text_before_cursor()
            .chars()
            .skip(start)
            .collect();
        let lcp = complete::common_prefix(&items);
        if lcp.chars().count() > word.chars().count() && lcp.starts_with(&word) {
            self.input.replace_before_cursor(start, &lcp);
        }
        self.completion_source = source;
        self.completion = Some(Completion::new(items, start));
        if self.completion.as_ref().is_some_and(|c| c.items.len() == 1) {
            self.accept_completion();
        }
    }

    fn accept_completion(&mut self) {
        let Some(c) = self.completion.take() else {
            return;
        };
        let item = c.current().to_string();
        self.input.replace_before_cursor(c.start, &item);
        let at_end = self.input.char_at_cursor().is_none();
        if at_end && !item.ends_with(['/', '=']) {
            self.input.insert(' ');
        }
    }

    /// Re-filter the open list after the word was edited.
    fn refresh_completion(&mut self) {
        let Some(c) = self.completion.as_mut() else {
            return;
        };
        let before: Vec<char> = self.input.text_before_cursor().chars().collect();
        if before.len() < c.start || before[c.start..].iter().any(|ch| ch.is_whitespace()) {
            self.completion = None;
            return;
        }
        let word: String = before[c.start..].iter().collect();
        if !c.filter(&word) {
            self.completion = None;
        }
    }

    /// When the main loop must call `tick` next, if a query is pending.
    pub fn deadline(&self) -> Option<Instant> {
        if let Some(q) = &self.query {
            return Some(match q.last_rx {
                Some(t) => (t + QUERY_QUIET).min(q.started + QUERY_MAX),
                None => q.started + QUERY_NO_REPLY,
            });
        }
        self.cleanup.as_ref().map(|c| match c.last_rx {
            Some(t) => (t + CLEANUP_QUIET).min(c.started + CLEANUP_MAX),
            None => c.started + CLEANUP_QUIET * 2,
        })
    }

    /// Finish a device query or cleanup whose time is up.
    pub fn tick(&mut self) {
        let Some(due) = self.deadline() else { return };
        if Instant::now() < due {
            return;
        }
        if let Some(c) = self.cleanup.take() {
            // Keep anything that is not the echo of the erased characters.
            let rest = complete::strip_erase_echo(&c.received);
            if !rest.is_empty() {
                self.sb.feed(&rest);
                self.process_completed();
            }
            self.flush_pending_submit();
            return;
        }
        let Some(q) = self.query.take() else { return };
        let reply = complete::parse_reply(&q.reply, &q.sent, &q.word);

        // Help text, and log lines that arrived meanwhile, are shown.
        for line in &reply.shown_lines {
            self.sb.insert_line(line, Attr::PLAIN);
            self.vocab.add_text(line);
        }
        let inline = reply.inline(&q.word);

        // The device only extended the word (several matches share a longer
        // prefix), or rang the bell: a second TAB makes it list the matches.
        let partial = inline.is_some() && !reply.word_done();
        if q.tabs == 1
            && reply.candidates.is_empty()
            && (partial || (inline.is_none() && reply.bell))
        {
            let word: String = reply
                .buffer
                .rsplit(char::is_whitespace)
                .next()
                .unwrap_or("")
                .to_string();
            if self.send(b"\t") {
                self.query = Some(Query {
                    sent: reply.buffer,
                    word,
                    reply: Vec::new(),
                    started: Instant::now(),
                    last_rx: None,
                    tabs: 2,
                    ..q
                });
                return;
            }
        }

        // Erase the partial line from the device: the input field stays the
        // only copy, and Enter sends the whole line.
        if reply.device_chars() > 0 {
            let bs = match self.backspace {
                BackspaceKey::Del => 0x7f,
                BackspaceKey::Bs => 0x08,
            };
            if self.send(&vec![bs; reply.device_chars()]) {
                self.cleanup = Some(Cleanup {
                    started: Instant::now(),
                    last_rx: None,
                    received: Vec::new(),
                });
            }
        }

        // Typed on (or Enter) while waiting: the answer no longer applies.
        let stale = self.submit_pending || self.input.text_before_cursor() != q.typed;
        if !stale {
            let word: String = q.typed.chars().skip(q.start).collect();
            let candidates = if !reply.candidates.is_empty() {
                reply.candidates
            } else if let Some(c) = inline {
                vec![c]
            } else {
                Vec::new()
            };
            if !candidates.is_empty() {
                self.open_completion(q.start, candidates, "device");
            } else if !(word.is_empty() && !reply.shown_lines.is_empty()) {
                // (Unless the device showed help: then nothing to complete.)
                self.complete_from_words(q.start, &word);
            }
        }
        if self.cleanup.is_none() {
            self.flush_pending_submit();
        }
    }

    /// Run an Enter or Tab that waited for the device.
    fn flush_pending_submit(&mut self) {
        if std::mem::take(&mut self.submit_pending) {
            self.tab_pending = false;
            self.submit();
        } else if std::mem::take(&mut self.tab_pending) {
            if self.completion.is_some() {
                self.accept_completion();
            } else {
                self.tab();
            }
        }
    }

    fn char_key(&mut self, key: KeyEvent) {
        let bytes = encode_key(key, self.eol, self.backspace);
        if bytes.is_empty() {
            return;
        }
        self.anchor = None;
        if self.send(&bytes) && self.echo {
            match key.code {
                KeyCode::Enter => self.sb.echo("\n"),
                KeyCode::Backspace => self.sb.echo("\x08"),
                KeyCode::Char(c) if key.modifiers.difference(KeyModifiers::SHIFT).is_empty() => {
                    self.sb.echo(c.encode_utf8(&mut [0; 4]))
                }
                _ => {}
            }
        }
    }

    fn paste(&mut self, text: &str) {
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        if let Some(p) = self.prompt.as_mut() {
            p.editor.insert_str(text.lines().next().unwrap_or(""));
            return;
        }
        match self.mode {
            Mode::Line => {
                let mut parts = text.split('\n').peekable();
                while let Some(part) = parts.next() {
                    self.input.insert_str(part);
                    if parts.peek().is_some() {
                        self.submit();
                    }
                }
            }
            Mode::Char => {
                let mut bytes = Vec::with_capacity(text.len());
                for part in text.split_inclusive('\n') {
                    match part.strip_suffix('\n') {
                        Some(s) => {
                            bytes.extend_from_slice(s.as_bytes());
                            bytes.extend_from_slice(self.eol.bytes());
                        }
                        None => bytes.extend_from_slice(part.as_bytes()),
                    }
                }
                self.anchor = None;
                if self.send(&bytes) && self.echo {
                    self.sb.echo(&text);
                }
            }
        }
    }

    // ----- prompts --------------------------------------------------------

    fn open_prompt(&mut self, kind: PromptKind, label: &'static str, initial: &str) {
        self.prompt = Some(Prompt {
            kind,
            label,
            editor: LineEditor::with_text(initial),
        });
    }

    fn prompt_key(&mut self, key: KeyEvent) {
        let Some(p) = self.prompt.as_mut() else {
            return;
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let e = &mut p.editor;
        match key.code {
            KeyCode::Esc => self.prompt = None,
            KeyCode::Char('c') if ctrl => self.prompt = None,
            KeyCode::Enter => {
                let p = self.prompt.take().unwrap();
                self.run_prompt(p.kind, p.editor.text().trim());
            }
            KeyCode::Backspace => e.backspace(),
            KeyCode::Delete => e.delete(),
            KeyCode::Left => e.left(),
            KeyCode::Right => e.right(),
            KeyCode::Home => e.home(),
            KeyCode::End => e.end(),
            KeyCode::Char('u') if ctrl => e.kill_to_start(),
            KeyCode::Char(c) if !ctrl => e.insert(c),
            _ => {}
        }
    }

    fn run_prompt(&mut self, kind: PromptKind, value: &str) {
        if value.is_empty() {
            return;
        }
        match kind {
            PromptKind::Capture => self.start_capture(expand_home(value)),
            PromptKind::Baud => match value.parse::<u32>() {
                Ok(baud) if baud > 0 => {
                    let r = self.writer.as_mut().map(|w| w.set_baud_rate(baud));
                    if let Some(Err(e)) = r {
                        self.flash(format!("Cannot set baud rate {baud}: {e}"));
                        return;
                    }
                    self.settings.lock().unwrap().baud = baud;
                    self.flash(format!("Baud rate set to {baud}"));
                }
                _ => self.flash(format!("Invalid baud rate: {value}")),
            },
            PromptKind::Hex => match parse_hex(value) {
                Ok(bytes) => {
                    if self.send(&bytes) {
                        self.flash(format!("Sent {} byte(s)", bytes.len()));
                    }
                }
                Err(e) => self.flash(e),
            },
        }
    }

    // ----- capture --------------------------------------------------------

    fn start_capture(&mut self, path: PathBuf) {
        match OpenOptions::new().create(true).append(true).open(&path) {
            Ok(f) => {
                self.sb
                    .system(&format!("*** capturing to {}", path.display()));
                self.capture = Some(Capture {
                    path,
                    file: BufWriter::new(f),
                });
            }
            Err(e) => {
                self.sb.system(&format!(
                    "*** cannot open capture file {}: {e}",
                    path.display()
                ));
            }
        }
    }

    /// Learn words from finished lines and write them to the capture file.
    fn process_completed(&mut self) {
        let lines = self.sb.take_completed();
        if lines.is_empty() {
            return;
        }
        for l in &lines {
            self.vocab.add_text(&l.text());
        }
        let Some(cap) = self.capture.as_mut() else {
            return;
        };
        let res = lines
            .iter()
            .try_for_each(|l| write_line(&mut cap.file, l, self.timestamps))
            .and_then(|_| cap.file.flush());
        if let Err(e) = res {
            let path = cap.path.display().to_string();
            self.capture = None;
            self.sb
                .system(&format!("*** capture to {path} stopped: {e}"));
        }
    }

    // ----- serial output --------------------------------------------------

    /// Send bytes to the device. Returns false (and tells the user) if it
    /// could not be sent.
    pub fn send(&mut self, bytes: &[u8]) -> bool {
        let Some(w) = self.writer.as_mut() else {
            self.flash("Not connected: nothing was sent");
            return false;
        };
        match w.write_all(bytes).and_then(|_| w.flush()) {
            Ok(()) => {
                self.tx_bytes += bytes.len() as u64;
                true
            }
            Err(e) => {
                self.flash(format!("Write failed: {e}"));
                false
            }
        }
    }

    fn send_break(&mut self) {
        let Some(w) = self.writer.as_mut() else {
            return self.flash("Not connected");
        };
        let r = w.set_break().map(|_| {
            std::thread::sleep(Duration::from_millis(250));
        });
        let r = r.and_then(|_| w.clear_break());
        match r {
            Ok(()) => self.flash("Break sent"),
            Err(e) => self.flash(format!("Break failed: {e}")),
        }
    }

    // ----- scrolling ------------------------------------------------------

    /// Width available for line content in the output area.
    pub fn content_width(&self) -> usize {
        self.out_width.saturating_sub(self.prefix_width()).max(1)
    }

    pub fn prefix_width(&self) -> usize {
        if self.timestamps && self.out_width > TIMESTAMP_WIDTH + 10 {
            TIMESTAMP_WIDTH
        } else {
            0
        }
    }

    pub fn scroll_up(&mut self, n: usize) {
        let w = self.content_width();
        let bottom = self.sb.bottom(w);
        let current = self.anchor.map_or(bottom, |a| self.sb.clamp(a, w));
        let mut target = self.sb.up(current, n, w);
        // Do not scroll past the point where the first line is at the top.
        let min = self
            .sb
            .down(self.sb.top(), self.out_height.saturating_sub(1), w);
        if target < min {
            target = min;
        }
        self.anchor = if target >= bottom { None } else { Some(target) };
    }

    pub fn scroll_down(&mut self, n: usize) {
        let Some(a) = self.anchor else { return };
        let w = self.content_width();
        let target = self.sb.down(a, n, w);
        self.anchor = if target >= self.sb.bottom(w) {
            None
        } else {
            Some(target)
        };
    }

    fn scroll_top(&mut self) {
        self.scroll_up(usize::MAX / 2);
    }

    /// Number of logical lines below the view while scrolled back.
    pub fn lines_below(&self) -> u64 {
        self.anchor
            .map_or(0, |a| self.sb.last_id().saturating_sub(a.line))
    }
}

fn on_off(b: bool) -> &'static str {
    if b { "on" } else { "off" }
}

fn write_line(f: &mut impl Write, line: &Line, timestamps: bool) -> std::io::Result<()> {
    if timestamps {
        write!(f, "[{}] ", line.time.format("%H:%M:%S%.3f"))?;
    }
    writeln!(f, "{}", line.text())
}

fn expand_home(p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(p)
}

/// The control byte for Ctrl+<c>.
pub fn ctrl_byte(c: char) -> Option<u8> {
    match c.to_ascii_lowercase() {
        c @ 'a'..='z' => Some(c as u8 - b'a' + 1),
        '@' | ' ' | '2' => Some(0),
        '[' | '3' => Some(0x1b),
        '\\' | '4' => Some(0x1c),
        ']' | '5' => Some(0x1d),
        '^' | '6' => Some(0x1e),
        '_' | '7' | '-' => Some(0x1f),
        '8' | '?' => Some(0x7f),
        _ => None,
    }
}

/// Bytes a key sends in character mode (VT100/xterm sequences).
pub fn encode_key(key: KeyEvent, eol: Eol, bs: BackspaceKey) -> Vec<u8> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let mut out = Vec::new();
    if alt {
        out.push(0x1b);
    }
    match key.code {
        KeyCode::Char(c) if ctrl => match ctrl_byte(c) {
            Some(b) => out.push(b),
            None => return Vec::new(),
        },
        KeyCode::Char(c) => out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
        KeyCode::Enter => out.extend_from_slice(eol.bytes()),
        KeyCode::Backspace => out.push(match bs {
            BackspaceKey::Del => 0x7f,
            BackspaceKey::Bs => 0x08,
        }),
        KeyCode::Tab => out.push(b'\t'),
        KeyCode::BackTab => out.extend_from_slice(b"\x1b[Z"),
        KeyCode::Esc => out.push(0x1b),
        KeyCode::Up => out.extend_from_slice(b"\x1b[A"),
        KeyCode::Down => out.extend_from_slice(b"\x1b[B"),
        KeyCode::Right => out.extend_from_slice(b"\x1b[C"),
        KeyCode::Left => out.extend_from_slice(b"\x1b[D"),
        KeyCode::Home => out.extend_from_slice(b"\x1b[H"),
        KeyCode::End => out.extend_from_slice(b"\x1b[F"),
        KeyCode::Insert => out.extend_from_slice(b"\x1b[2~"),
        KeyCode::Delete => out.extend_from_slice(b"\x1b[3~"),
        KeyCode::F(n @ 1..=4) => out.extend_from_slice(&[0x1b, b'O', b'P' + n - 1]),
        KeyCode::F(n @ 5..=12) => {
            let code = [15, 17, 18, 19, 20, 21, 23, 24][(n - 5) as usize];
            out.extend_from_slice(format!("\x1b[{code}~").as_bytes());
        }
        _ => return Vec::new(),
    }
    out
}

/// Parse "01 02 ff", "0x01,0x02", or "0102ff".
pub fn parse_hex(s: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    for tok in s
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|t| !t.is_empty())
    {
        let t = tok
            .strip_prefix("0x")
            .or_else(|| tok.strip_prefix("0X"))
            .unwrap_or(tok);
        let t = if t.len() % 2 == 1 {
            format!("0{t}")
        } else {
            t.to_string()
        };
        for i in (0..t.len()).step_by(2) {
            let pair = t
                .get(i..i + 2)
                .ok_or_else(|| format!("Invalid hex: {tok}"))?;
            out.push(u8::from_str_radix(pair, 16).map_err(|_| format!("Invalid hex: {tok}"))?);
        }
    }
    if out.is_empty() {
        return Err("No bytes given".into());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_parsing() {
        assert_eq!(parse_hex("01 02 ff").unwrap(), [1, 2, 255]);
        assert_eq!(parse_hex("0x1,0x0a").unwrap(), [1, 10]);
        assert_eq!(parse_hex("deadBEEF").unwrap(), [0xde, 0xad, 0xbe, 0xef]);
        assert!(parse_hex("zz").is_err());
        assert!(parse_hex("").is_err());
    }

    #[test]
    fn char_mode_key_encoding() {
        let k = |code, m| KeyEvent::new(code, m);
        let none = KeyModifiers::NONE;
        assert_eq!(
            encode_key(
                k(KeyCode::Char('c'), KeyModifiers::CONTROL),
                Eol::Cr,
                BackspaceKey::Del
            ),
            [3]
        );
        assert_eq!(
            encode_key(k(KeyCode::Enter, none), Eol::Crlf, BackspaceKey::Del),
            b"\r\n"
        );
        assert_eq!(
            encode_key(k(KeyCode::Up, none), Eol::Cr, BackspaceKey::Del),
            b"\x1b[A"
        );
        assert_eq!(
            encode_key(k(KeyCode::Backspace, none), Eol::Cr, BackspaceKey::Bs),
            [8]
        );
        assert_eq!(
            encode_key(
                k(KeyCode::Char('x'), KeyModifiers::ALT),
                Eol::Cr,
                BackspaceKey::Del
            ),
            b"\x1bx"
        );
        assert_eq!(
            encode_key(k(KeyCode::Char('ž'), none), Eol::Cr, BackspaceKey::Del),
            "ž".as_bytes()
        );
    }
}
