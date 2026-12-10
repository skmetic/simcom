//! Tab completion for the input line.
//!
//! Candidates come from words slickom has seen: lines received from the device
//! (command names in `help` output, file names from `ls`...), lines you sent,
//! and an optional word-list file. Nothing is sent to the device to complete.

use std::collections::HashMap;

use crate::scrollback::Scrollback;

/// Most words kept; the least recently seen are dropped beyond this.
const MAX_WORDS: usize = 50_000;
const MIN_WORD_LEN: usize = 2;
const MAX_WORD_LEN: usize = 80;
/// Most candidates offered in the list.
const MAX_CANDIDATES: usize = 500;

#[derive(Default)]
pub struct Vocabulary {
    /// Word -> when it was last seen (a counter, higher is more recent).
    words: HashMap<String, u64>,
    clock: u64,
}

impl Vocabulary {
    pub fn new() -> Self {
        Self::default()
    }

    /// Learn the words in a line of text.
    pub fn add_text(&mut self, text: &str) {
        for token in tokens(text) {
            self.add_word(token);
            // For paths, also learn each part, so "/etc/pa" can complete
            // "passwd" after an `ls /etc`, and "ttyUSB0" is known on its own.
            if token.contains('/') {
                for part in token.split('/') {
                    self.add_word(part);
                }
            }
        }
    }

    /// Learn one word as is (used for word-list files).
    pub fn add_word(&mut self, word: &str) {
        let n = word.chars().count();
        if !(MIN_WORD_LEN..=MAX_WORD_LEN).contains(&n) || !word.chars().any(char::is_alphabetic) {
            return;
        }
        self.clock += 1;
        if let Some(t) = self.words.get_mut(word) {
            *t = self.clock;
            return;
        }
        self.words.insert(word.to_string(), self.clock);
        if self.words.len() > MAX_WORDS {
            self.evict();
        }
    }

    /// Drop the oldest tenth of the words.
    fn evict(&mut self) {
        let mut times: Vec<u64> = self.words.values().copied().collect();
        let cut = times.len() / 10;
        let (_, nth, _) = times.select_nth_unstable(cut);
        let limit = *nth;
        self.words.retain(|_, t| *t > limit);
    }

    /// Words that start with `prefix` (but are longer than it), sorted.
    /// Falls back to a case-insensitive match when there is no exact one.
    pub fn candidates(&self, prefix: &str) -> Vec<String> {
        if prefix.is_empty() {
            return Vec::new();
        }
        let mut out: Vec<String> = self
            .words
            .keys()
            .filter(|w| w.len() > prefix.len() && w.starts_with(prefix))
            .cloned()
            .collect();
        if out.is_empty() {
            let lower = prefix.to_lowercase();
            out = self
                .words
                .keys()
                .filter(|w| w.to_lowercase().starts_with(&lower) && w.as_str() != prefix)
                .cloned()
                .collect();
        }
        out.sort();
        out.truncate(MAX_CANDIDATES);
        out
    }
}

/// Split text into words. Separators are whitespace, quotes and brackets;
/// trailing punctuation such as ':' or ',' is dropped ("eth0:" -> "eth0").
pub fn tokens(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| c.is_whitespace() || "\"'`()[]{}<>;|&,".contains(c))
        .map(|t| {
            t.trim_end_matches(['.', ':', '!', '?'])
                .trim_start_matches(['.', ':'])
        })
        .filter(|t| !t.is_empty())
}

/// Longest common prefix of all strings (by characters).
pub fn common_prefix(items: &[String]) -> String {
    let Some(first) = items.first() else {
        return String::new();
    };
    let mut len = first.len();
    for s in &items[1..] {
        len = first
            .char_indices()
            .zip(s.chars())
            .take_while(|((_, a), b)| a == b)
            .last()
            .map_or(0, |((i, a), _)| i + a.len_utf8())
            .min(len);
    }
    first[..len].to_string()
}

/// An open completion list.
pub struct Completion {
    /// Everything offered when the list opened.
    all: Vec<String>,
    /// The entries still matching what is typed.
    pub items: Vec<String>,
    pub selected: usize,
    /// Index (in characters of the input) where the completed word starts.
    pub start: usize,
    /// First item shown (the list scrolls when it is long).
    pub offset: usize,
}

impl Completion {
    pub fn new(items: Vec<String>, start: usize) -> Self {
        Completion {
            all: items.clone(),
            items,
            selected: 0,
            start,
            offset: 0,
        }
    }

    /// Keep the entries that start with `word`. Returns false when nothing
    /// is left (or only `word` itself), meaning the list should close.
    pub fn filter(&mut self, word: &str) -> bool {
        let keep = |case: bool| -> Vec<String> {
            self.all
                .iter()
                .filter(|i| {
                    if case {
                        i.starts_with(word)
                    } else {
                        i.to_lowercase().starts_with(&word.to_lowercase())
                    }
                })
                .cloned()
                .collect()
        };
        let mut items = keep(true);
        if items.is_empty() {
            items = keep(false);
        }
        if items.is_empty() || (items.len() == 1 && items[0] == word) {
            return false;
        }
        let current = self.items.get(self.selected).cloned();
        self.selected = current
            .and_then(|c| items.iter().position(|i| *i == c))
            .unwrap_or(0);
        self.items = items;
        true
    }

    pub fn next(&mut self) {
        self.selected = (self.selected + 1) % self.items.len();
    }

    pub fn prev(&mut self) {
        self.selected = (self.selected + self.items.len() - 1) % self.items.len();
    }

    pub fn current(&self) -> &str {
        &self.items[self.selected]
    }
}

/// What a device answered to "<partial command><TAB>".
#[derive(Debug, Default, PartialEq)]
pub struct Reply {
    /// Completions the device listed for the word.
    pub candidates: Vec<String>,
    /// The device's line buffer after the reply (to be erased).
    pub buffer: String,
    /// Lines to show in the output: help text, or log lines that arrived
    /// meanwhile.
    pub shown_lines: Vec<String>,
    /// The device rang the bell (bash-style "ambiguous, press Tab again").
    pub bell: bool,
}

impl Reply {
    pub fn device_chars(&self) -> usize {
        self.buffer.chars().count()
    }

    /// The last word of the device's line, if the device extended `word`
    /// in place.
    pub fn inline(&self, word: &str) -> Option<String> {
        let last = self.buffer.trim_end().rsplit(char::is_whitespace).next()?;
        extends(last, word).then(|| last.to_string())
    }

    /// The device finished the word (added a space after it), which means it
    /// was the only match.
    pub fn word_done(&self) -> bool {
        self.buffer.ends_with(char::is_whitespace)
    }
}

/// `t` is a longer word starting with `word` (ignoring case, as consoles
/// such as Joan's match commands case-insensitively).
fn extends(t: &str, word: &str) -> bool {
    !word.is_empty()
        && t.chars().count() > word.chars().count()
        && t.to_lowercase().starts_with(&word.to_lowercase())
}

/// Understand the device's answer. Handles the usual console styles:
/// * one match, or a longer common prefix: the device echoes the extra
///   characters into its line (`wif` + TAB -> `wifi_connect `);
/// * several matches: a newline, the matches (one or several per line), and
///   then the prompt with the partial line again;
/// * after a space (Joan): the command's help text, then the prompt again.
pub fn parse_reply(bytes: &[u8], sent: &str, word: &str) -> Reply {
    // Let the terminal emulator resolve CR, backspaces and colours.
    let mut sb = Scrollback::new(10_000);
    sb.feed(bytes);
    let mut lines: Vec<String> = (sb.first_id()..=sb.last_id())
        .filter_map(|i| sb.get(i))
        .map(|l| l.text())
        .collect();
    let last_raw: String = sb
        .get(sb.last_id())
        .map(|l| l.cells.iter().map(|c| c.ch).collect())
        .unwrap_or_default();
    lines.pop();

    let sent_trim = sent.trim_end();
    let mut candidates: Vec<String> = Vec::new();
    let mut shown_lines = Vec::new();
    let mut help_words: Vec<String> = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        if line.trim().is_empty()
            || (i == 0 && (sent_trim.ends_with(line.trim()) || line.ends_with(sent_trim)))
        {
            continue; // blank, or the echo of what was sent
        }
        let toks: Vec<&str> = tokens(line).collect();
        if !toks.is_empty() && toks.iter().all(|t| extends(t, word)) {
            // A line of matches.
            for t in toks {
                if !candidates.iter().any(|c| c == t) {
                    candidates.push(t.to_string());
                }
            }
        } else {
            // Help text or unrelated output: show it, but its words may
            // still complete an argument ("log s" + help "log <set|get>").
            help_words.extend(
                toks.iter()
                    .filter(|t| extends(t, word))
                    .map(|t| t.to_string()),
            );
            shown_lines.push(line.clone());
        }
    }
    if candidates.is_empty() {
        for w in help_words {
            if !candidates.contains(&w) {
                candidates.push(w);
            }
        }
    }

    // The device's line buffer: on the last line, from where the sent text
    // starts (after the prompt). Without a newline the reply is the echo
    // (or, with echo off, just the added characters).
    let buffer = match last_raw.find(sent) {
        Some(i) => last_raw[i..].to_string(),
        None if lines.is_empty() => format!("{sent}{last_raw}"),
        None => sent.to_string(),
    };
    Reply {
        candidates,
        buffer,
        shown_lines,
        bell: bytes.contains(&0x07),
    }
}

/// Remove a device's echo of erased characters ("\b \b", or a bare "\b")
/// from what arrived during cleanup; whatever is left is real output.
pub fn strip_erase_echo(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"\x08 \x08") {
            i += 3;
        } else if bytes[i] == 0x08 || bytes[i] == 0x07 {
            i += 1;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn learns_words_and_completes() {
        let mut v = Vocabulary::new();
        v.add_text("eth0: flags=4163<UP,BROADCAST>  mtu 1500");
        v.add_text("bin  boot  dev  etc  home  /dev/ttyUSB0");
        v.add_text("printenv - print environment variables");
        assert_eq!(
            v.candidates("et"),
            ["eth0", "etc"].map(String::from).to_vec().tap_sort()
        );
        assert_eq!(v.candidates("pri"), ["print", "printenv"]);
        assert_eq!(v.candidates("tty"), ["ttyUSB0"]);
        assert_eq!(v.candidates("/dev/t"), ["/dev/ttyUSB0"]);
        // No numbers-only words, no exact match of the prefix itself.
        assert!(v.candidates("15").is_empty());
        assert!(v.candidates("print").contains(&"printenv".to_string()));
        assert!(!v.candidates("print").contains(&"print".to_string()));
    }

    #[test]
    fn case_insensitive_fallback() {
        let mut v = Vocabulary::new();
        v.add_word("AT+CGMI");
        assert_eq!(v.candidates("at+c"), ["AT+CGMI"]);
    }

    #[test]
    fn common_prefix_works() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(common_prefix(&s(&["printenv", "print"])), "print");
        assert_eq!(common_prefix(&s(&["čaj", "čas"])), "ča");
        assert_eq!(common_prefix(&s(&["a", "b"])), "");
    }

    #[test]
    fn evicts_oldest() {
        let mut v = Vocabulary::new();
        for i in 0..MAX_WORDS + 1 {
            v.add_word(&format!("w{i}"));
        }
        assert!(v.words.len() <= MAX_WORDS);
        assert!(v.words.contains_key(&format!("w{MAX_WORDS}")));
        assert!(!v.words.contains_key("w0"));
    }

    #[test]
    fn reply_single_match_completed_inline() {
        let r = parse_reply(b"wifi_connect ", "wif", "wif");
        assert_eq!(r.inline("wif").as_deref(), Some("wifi_connect"));
        assert!(r.word_done());
        assert_eq!(r.device_chars(), 13);
        // Echo off: only the added characters arrive.
        let r = parse_reply(b"i_connect ", "wif", "wif");
        assert_eq!(
            (r.inline("wif").as_deref(), r.device_chars()),
            (Some("wifi_connect"), 13)
        );
    }

    #[test]
    fn reply_joan_prefix_then_list() {
        // First TAB: Joan extends to the common prefix, no space.
        let r = parse_reply(b"net_", "net", "net");
        assert_eq!(r.inline("net").as_deref(), Some("net_"));
        assert!(!r.word_done() && r.candidates.is_empty());
        // Second TAB (nothing echoed): the list, then the prompt again.
        let r = parse_reply(
            b"\r\r\nnet_info\r\r\nnet_scan\r\r\nnet_status\r\r\n> net_",
            "net_",
            "net_",
        );
        assert_eq!(r.candidates, ["net_info", "net_scan", "net_status"]);
        assert_eq!(r.device_chars(), 4);
        assert!(r.shown_lines.is_empty());
    }

    #[test]
    fn reply_list_several_per_line() {
        let r = parse_reply(
            b"wif\r\nwifi_connect  wifi_scan  wifi_status\r\n$ wif",
            "wif",
            "wif",
        );
        assert_eq!(r.candidates, ["wifi_connect", "wifi_scan", "wifi_status"]);
        assert_eq!(r.device_chars(), 3);
    }

    #[test]
    fn reply_joan_help_after_space() {
        let r = parse_reply(
            b"uptime \r\r\nuptime: Display system uptime\r\r\n> uptime ",
            "uptime ",
            "",
        );
        assert!(r.candidates.is_empty());
        assert_eq!(r.shown_lines, ["uptime: Display system uptime"]);
        assert_eq!(r.device_chars(), 7);
        // With a partial argument, words from the help text are offered.
        let r = parse_reply(
            b"log s\r\r\nlog <set|show> <level>\r\r\n> log s",
            "log s",
            "s",
        );
        assert_eq!(r.candidates, ["set", "show"]);
    }

    #[test]
    fn reply_with_log_line_in_between() {
        let r = parse_reply(
            b"\r\n[ 12.3] battery: 87%\r\nreboot\r\nreset\r\n> re",
            "re",
            "re",
        );
        assert_eq!(r.candidates, ["reboot", "reset"]);
        assert_eq!(r.shown_lines, ["[ 12.3] battery: 87%"]);
    }

    #[test]
    fn reply_nothing_or_bell() {
        let r = parse_reply(b"", "xyz", "xyz");
        assert_eq!(
            (r.candidates.len(), r.device_chars(), r.bell),
            (0, 3, false)
        );
        let r = parse_reply(b"xyz\x07", "xyz", "xyz");
        assert_eq!((r.inline("xyz"), r.device_chars(), r.bell), (None, 3, true));
    }

    #[test]
    fn erase_echo_is_removed() {
        assert_eq!(strip_erase_echo(b"\x08 \x08\x08 \x08"), b"");
        assert_eq!(
            strip_erase_echo(b"\x08 \x08[ 1.0] log\r\n\x08"),
            b"[ 1.0] log\r\n"
        );
    }

    #[test]
    fn list_filters_as_you_type() {
        let mut c = Completion::new(vec!["reboot".into(), "reset".into(), "restart".into()], 0);
        c.selected = 2;
        assert!(c.filter("res"));
        assert_eq!(c.items, ["reset", "restart"]);
        assert_eq!(c.current(), "restart");
        assert!(!c.filter("resx"));
    }

    trait TapSort {
        fn tap_sort(self) -> Self;
    }
    impl TapSort for Vec<String> {
        fn tap_sort(mut self) -> Self {
            self.sort();
            self
        }
    }
}
