//! The ntfy wire format and everything that decides what to trust in it.
//!
//! A server (and anyone who can publish to a topic) controls every field of a message, so each one is cleaned here
//! before it reaches the screen, the history file or the shell: text is length-limited and stripped of control
//! characters, and only plain web addresses (`http`/`https`) are ever kept as click targets.

use crate::config::{MAX_TOPIC_LEN, validate_topic};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

pub const MAX_LINE_BYTES: usize = 256 * 1024;
const MAX_TITLE_CHARS: usize = 200;
const MAX_MESSAGE_CHARS: usize = 4000;
const MAX_TAGS: usize = 10;
const MAX_TAG_CHARS: usize = 40;
const MAX_ACTIONS: usize = 3;
const MAX_LABEL_CHARS: usize = 40;
const MAX_URL_CHARS: usize = 2048;

#[derive(Debug, Clone, Deserialize)]
pub struct WireEvent {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub time: i64,
    #[serde(default)]
    pub event: String,
    #[serde(default)]
    pub topic: String,
    pub title: Option<String>,
    pub message: Option<String>,
    pub priority: Option<i64>,
    pub tags: Option<Vec<String>>,
    pub click: Option<String>,
    pub actions: Option<Vec<WireAction>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WireAction {
    #[serde(default)]
    pub action: String,
    #[serde(default)]
    pub label: String,
    pub url: Option<String>,
}

/// A button on a notification that opens a web page.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NoteAction {
    pub label: String,
    pub url: String,
}

/// One received message, cleaned and ready to show or store.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Note {
    pub server_id: String,
    pub server_name: String,
    pub topic: String,
    pub id: String,
    /// Unix seconds, as the server stamped it.
    pub time: i64,
    pub title: Option<String>,
    pub message: String,
    /// 1 (min) to 5 (max). 3 is the default.
    pub priority: u8,
    pub tags: Vec<String>,
    pub click: Option<String>,
    pub actions: Vec<NoteAction>,
}

impl Note {
    /// `None` for anything that is not a well-formed `message` event. Keep-alives, open events, deletions and junk all land here.
    pub fn from_wire(ev: &WireEvent, server_id: &str, server_name: &str) -> Option<Note> {
        if ev.event != "message" {
            return None;
        }
        if ev.id.is_empty() || ev.id.len() > 64 || !ev.id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
            return None;
        }
        if ev.topic.len() > MAX_TOPIC_LEN || validate_topic(&ev.topic).is_err() {
            return None;
        }
        let message = clean_text(ev.message.as_deref().unwrap_or(""), MAX_MESSAGE_CHARS, true);
        let title = ev.title.as_deref().map(|t| clean_text(t, MAX_TITLE_CHARS, false)).filter(|t| !t.is_empty());
        let priority = ev.priority.map(|p| p.clamp(1, 5) as u8).unwrap_or(3);
        let tags = ev.tags.iter().flatten().map(|t| clean_text(t, MAX_TAG_CHARS, false)).filter(|t| !t.is_empty()).take(MAX_TAGS).collect();
        let click = ev.click.as_deref().and_then(safe_web_url);
        let actions = ev
            .actions
            .iter()
            .flatten()
            .filter(|a| a.action == "view")
            .filter_map(|a| {
                let url = a.url.as_deref().and_then(safe_web_url)?;
                let label = clean_text(&a.label, MAX_LABEL_CHARS, false);
                (!label.is_empty()).then_some(NoteAction { label, url })
            })
            .take(MAX_ACTIONS)
            .collect();
        Some(Note {
            server_id: server_id.to_string(),
            server_name: clean_text(server_name, 80, false),
            topic: ev.topic.clone(),
            id: ev.id.clone(),
            time: ev.time,
            title,
            message,
            priority,
            tags,
            click,
            actions,
        })
    }

    pub fn heading(&self) -> &str {
        self.title.as_deref().unwrap_or(&self.topic)
    }
}

/// Removes control characters (keeping newlines when asked), collapses runs of blank lines and cuts to `max` characters.
pub fn clean_text(s: &str, max: usize, keep_newlines: bool) -> String {
    let mut out = String::with_capacity(s.len().min(max * 4));
    let mut count = 0;
    let mut newline_run = 0;
    for ch in s.replace("\r\n", "\n").chars() {
        let ch = match ch {
            '\n' if keep_newlines => '\n',
            '\n' | '\t' => ' ',
            c if c.is_control() => continue,
            // Bidirectional overrides can make text read differently from how it is stored.
            '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{200e}' | '\u{200f}' => continue,
            c => c,
        };
        if ch == '\n' {
            newline_run += 1;
            if newline_run > 2 {
                continue;
            }
        } else {
            newline_run = 0;
        }
        if count == max {
            out.push('…');
            break;
        }
        out.push(ch);
        count += 1;
    }
    out.trim().to_string()
}

/// The address if it is a plain `http` or `https` web address, otherwise `None`.
/// Click targets come from whoever can publish to a topic, so `file:`, `ms-msdt:`, `javascript:` and friends are never opened.
pub fn safe_web_url(s: &str) -> Option<String> {
    let s = s.trim();
    if s.is_empty() || s.len() > MAX_URL_CHARS || s.chars().any(char::is_control) {
        return None;
    }
    let url = url::Url::parse(s).ok()?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none_or(str::is_empty) {
        return None;
    }
    Some(url.to_string())
}

/// The streaming address for several topics at once: `<base>/a,b,c/json?since=<unix seconds>`.
/// `base` must come from `config::normalise_url` and every topic from `config::validate_topic`.
pub fn stream_url(base: &str, topics: &[&str], since: i64) -> String {
    format!("{base}/{}/json?since={since}", topics.join(","))
}

/// Splits a byte stream into lines without ever holding more than `MAX_LINE_BYTES` of a single line.
#[derive(Default)]
pub struct LineSplitter {
    buf: Vec<u8>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct LineTooLong;

impl LineSplitter {
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<Vec<u8>>, LineTooLong> {
        let mut lines = Vec::new();
        for &b in chunk {
            if b == b'\n' {
                let mut line = std::mem::take(&mut self.buf);
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                if !line.is_empty() {
                    lines.push(line);
                }
            } else {
                if self.buf.len() >= MAX_LINE_BYTES {
                    self.buf.clear();
                    return Err(LineTooLong);
                }
                self.buf.push(b);
            }
        }
        Ok(lines)
    }
}

pub fn parse_line(line: &[u8]) -> Option<WireEvent> {
    serde_json::from_slice(line).ok()
}

/// 1, 2, 4 ... units up to 60, back to 1 after a healthy connection. A unit is one second in the app.
#[derive(Debug)]
pub struct Backoff {
    attempt: u32,
    unit: Duration,
}

impl Default for Backoff {
    fn default() -> Self {
        Self::new(Duration::from_secs(1))
    }
}

impl Backoff {
    pub fn new(unit: Duration) -> Self {
        Self { attempt: 0, unit }
    }

    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Duration {
        let units = (1u32 << self.attempt.min(6)).min(60);
        self.attempt = self.attempt.saturating_add(1);
        self.unit * units
    }

    pub fn reset(&mut self) {
        self.attempt = 0;
    }
}

/// After waking from sleep a server may hand over dozens of old messages at once. This lets the first few raise a
/// notification and folds the rest into one "N more messages" summary.
pub struct ToastLimiter {
    window: Duration,
    max_per_window: usize,
    window_start: Option<Instant>,
    shown: usize,
    suppressed: usize,
}

impl ToastLimiter {
    pub fn new(max_per_window: usize, window: Duration) -> Self {
        Self { window, max_per_window, window_start: None, shown: 0, suppressed: 0 }
    }

    /// True if this message may raise its own notification.
    pub fn admit(&mut self, now: Instant) -> bool {
        self.roll(now);
        if self.shown < self.max_per_window {
            self.shown += 1;
            true
        } else {
            self.suppressed += 1;
            false
        }
    }

    /// How many notifications were folded away, once the busy window is over. Call it now and then.
    pub fn take_summary(&mut self, now: Instant) -> Option<usize> {
        if let Some(start) = self.window_start
            && now.duration_since(start) >= self.window
            && self.suppressed > 0
        {
            let n = self.suppressed;
            self.suppressed = 0;
            self.shown = 0;
            self.window_start = None;
            return Some(n);
        }
        None
    }

    fn roll(&mut self, now: Instant) {
        match self.window_start {
            None => self.window_start = Some(now),
            Some(start) if now.duration_since(start) >= self.window && self.suppressed == 0 => {
                self.window_start = Some(now);
                self.shown = 0;
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(json: &str) -> WireEvent {
        serde_json::from_str(json).unwrap()
    }

    fn note(json: &str) -> Option<Note> {
        Note::from_wire(&ev(json), "srv", "Home")
    }

    #[test]
    fn a_normal_message_is_read() {
        let n = note(r#"{"id":"abc123","time":1700000000,"event":"message","topic":"demo-alerts","title":"Bill due","message":"Pay $90 by Friday","priority":4,"tags":["warning","bill"],"click":"https://example.com/pay","actions":[{"action":"view","label":"Open","url":"https://example.com/x"}]}"#).unwrap();
        assert_eq!((n.topic.as_str(), n.priority, n.time), ("demo-alerts", 4, 1_700_000_000));
        assert_eq!(n.heading(), "Bill due");
        assert_eq!(n.tags, ["warning", "bill"]);
        assert_eq!(n.click.as_deref(), Some("https://example.com/pay"));
        assert_eq!(n.actions, [NoteAction { label: "Open".into(), url: "https://example.com/x".into() }]);
    }

    #[test]
    fn only_message_events_become_notes() {
        for e in ["open", "keepalive", "message_delete", "message_clear", "poll_request", "", "MESSAGE"] {
            assert!(note(&format!(r#"{{"id":"a1","event":"{e}","topic":"t","message":"x"}}"#)).is_none(), "{e}");
        }
    }

    #[test]
    fn defaults_fill_the_gaps_and_priority_is_clamped() {
        let n = note(r#"{"id":"a1","event":"message","topic":"t"}"#).unwrap();
        assert_eq!((n.priority, n.message.as_str(), n.heading()), (3, "", "t"));
        assert_eq!(note(r#"{"id":"a1","event":"message","topic":"t","priority":99}"#).unwrap().priority, 5);
        assert_eq!(note(r#"{"id":"a1","event":"message","topic":"t","priority":-4}"#).unwrap().priority, 1);
        assert!(note(r#"{"id":"a1","event":"message","topic":"t","tags":null,"actions":null}"#).is_some());
    }

    #[test]
    fn bad_ids_and_topics_are_dropped() {
        assert!(note(r#"{"id":"","event":"message","topic":"t"}"#).is_none());
        assert!(note(r#"{"id":"a b","event":"message","topic":"t"}"#).is_none());
        assert!(note(r#"{"id":"a1","event":"message","topic":"../x"}"#).is_none());
        assert!(note(r#"{"id":"a1","event":"message","topic":""}"#).is_none());
    }

    #[test]
    fn only_web_addresses_can_be_click_targets() {
        for bad in [
            "file:///c:/windows/system32/calc.exe",
            "ms-msdt:/id",
            "javascript:alert(1)",
            "\\\\server\\share",
            "calc.exe",
            "ftp://x/y",
            "http://",
            "https://x/\u{7}",
            "",
        ] {
            assert!(safe_web_url(bad).is_none(), "{bad}");
        }
        assert_eq!(safe_web_url(" https://example.com/a?b=1 ").as_deref(), Some("https://example.com/a?b=1"));
        let n = note(r#"{"id":"a1","event":"message","topic":"t","click":"file:///c:/x","actions":[{"action":"view","label":"Go","url":"ms-settings:"},{"action":"http","label":"Run","url":"https://example.com/hook"},{"action":"broadcast","label":"B"}]}"#).unwrap();
        assert!(n.click.is_none());
        assert!(n.actions.is_empty());
    }

    #[test]
    fn text_is_cleaned_and_cut() {
        assert_eq!(clean_text("a\u{0}b\u{7}c", 10, true), "abc");
        assert_eq!(clean_text("a\u{202e}b", 10, true), "ab");
        assert_eq!(clean_text("line1\r\nline2", 50, true), "line1\nline2");
        assert_eq!(clean_text("line1\nline2", 50, false), "line1 line2");
        assert_eq!(clean_text("a\n\n\n\n\n\nb", 50, true), "a\n\nb");
        assert_eq!(clean_text("abcdefghij", 5, true), "abcde…");
        assert_eq!(clean_text("abcde", 5, true), "abcde");
        assert_eq!(clean_text("ééééé", 3, true).chars().count(), 4);
        let n =
            note(&format!(r#"{{"id":"a1","event":"message","topic":"t","message":"{}","title":"{}"}}"#, "m".repeat(9000), "t".repeat(900)))
                .unwrap();
        assert!(n.message.chars().count() <= MAX_MESSAGE_CHARS + 1);
        assert!(n.title.unwrap().chars().count() <= MAX_TITLE_CHARS + 1);
    }

    #[test]
    fn at_most_ten_tags_and_three_buttons() {
        let tags: Vec<String> = (0..30).map(|i| format!("\"t{i}\"")).collect();
        let actions: Vec<String> =
            (0..9).map(|i| format!(r#"{{"action":"view","label":"L{i}","url":"https://example.com/{i}"}}"#)).collect();
        let n =
            note(&format!(r#"{{"id":"a1","event":"message","topic":"t","tags":[{}],"actions":[{}]}}"#, tags.join(","), actions.join(",")))
                .unwrap();
        assert_eq!((n.tags.len(), n.actions.len()), (10, 3));
    }

    #[test]
    fn the_stream_address_lists_topics_and_the_resume_point() {
        assert_eq!(stream_url("https://ntfy.sh", &["a", "b-c"], 1700000000), "https://ntfy.sh/a,b-c/json?since=1700000000");
        assert_eq!(stream_url("http://ntfy.example.invalid:8090/ntfy", &["x"], 0), "http://ntfy.example.invalid:8090/ntfy/x/json?since=0");
    }

    #[test]
    fn lines_are_split_across_chunks_and_junk_is_ignored() {
        let mut s = LineSplitter::default();
        assert!(s.push(b"{\"a\":").unwrap().is_empty());
        let lines = s.push(b"1}\r\n\r\n{\"b\":2}\n{\"c\"").unwrap();
        assert_eq!(lines, [b"{\"a\":1}".to_vec(), b"{\"b\":2}".to_vec()]);
        assert_eq!(s.push(b":3}\n").unwrap(), [b"{\"c\":3}".to_vec()]);
        assert!(parse_line(b"not json").is_none());
        assert!(parse_line(b"{\"id\":\"x\"}").is_some());
    }

    #[test]
    fn an_endless_line_is_refused_rather_than_buffered() {
        let mut s = LineSplitter::default();
        let chunk = vec![b'x'; 64 * 1024];
        let mut failed = false;
        for _ in 0..8 {
            if s.push(&chunk).is_err() {
                failed = true;
                break;
            }
        }
        assert!(failed);
    }

    #[test]
    fn backoff_doubles_to_a_minute_and_resets() {
        let mut b = Backoff::default();
        let secs: Vec<u64> = (0..9).map(|_| b.next().as_secs()).collect();
        assert_eq!(secs, [1, 2, 4, 8, 16, 32, 60, 60, 60]);
        b.reset();
        assert_eq!(b.next().as_secs(), 1);
    }

    #[test]
    fn a_burst_shows_a_few_toasts_then_one_summary() {
        let t0 = Instant::now();
        let mut l = ToastLimiter::new(3, Duration::from_secs(10));
        let shown: Vec<bool> = (0..8).map(|_| l.admit(t0)).collect();
        assert_eq!(shown, [true, true, true, false, false, false, false, false]);
        assert_eq!(l.take_summary(t0 + Duration::from_secs(5)), None);
        assert_eq!(l.take_summary(t0 + Duration::from_secs(11)), Some(5));
        assert_eq!(l.take_summary(t0 + Duration::from_secs(12)), None);
        assert!(l.admit(t0 + Duration::from_secs(12)));
    }

    #[test]
    fn a_quiet_trickle_is_never_limited() {
        let t0 = Instant::now();
        let mut l = ToastLimiter::new(3, Duration::from_secs(10));
        for i in 0..50 {
            assert!(l.admit(t0 + Duration::from_secs(i * 11)));
        }
        assert_eq!(l.take_summary(t0 + Duration::from_secs(1000)), None);
    }
}
