//! The log of this session (UI-16): what the app and its transfer code said,
//! kept in memory with secrets removed, one click away from any failure.
//!
//! Lines come from the app's own events (failed jobs, folders that could not
//! be read, connections that failed) and from the `tracing` output of every
//! crate. Nothing is written to disk and nothing leaves the computer.

use regex::Regex;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

/// How many lines are kept; older ones are dropped.
pub const CAPACITY: usize = 2000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Debug,
    Info,
    Warning,
    Error,
}

impl Level {
    pub fn word(self) -> &'static str {
        match self {
            Level::Debug => "debug",
            Level::Info => "info",
            Level::Warning => "warning",
            Level::Error => "error",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub at_ms: i64,
    pub level: Level,
    /// Which part said it: `queue`, `files`, or a crate name.
    pub source: String,
    /// Already redacted.
    pub text: String,
    pub job: Option<i64>,
}

impl Line {
    /// The line as it is shown and copied.
    pub fn render(&self) -> String {
        let time = chrono::DateTime::from_timestamp_millis(self.at_ms)
            .map(|t| t.with_timezone(&chrono::Local).format("%H:%M:%S%.3f").to_string())
            .unwrap_or_default();
        let job = self.job.map(|j| format!(" job {j}")).unwrap_or_default();
        format!("{time} {:<7} {}{job}: {}", self.level.word(), self.source, self.text)
    }
}

fn buffer() -> &'static Mutex<VecDeque<Line>> {
    static BUFFER: OnceLock<Mutex<VecDeque<Line>>> = OnceLock::new();
    BUFFER.get_or_init(|| Mutex::new(VecDeque::with_capacity(256)))
}

/// Counts every line ever recorded, so views know when to draw again.
static RECORDED: AtomicU64 = AtomicU64::new(0);

pub fn recorded() -> u64 {
    RECORDED.load(Ordering::Relaxed)
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Add a line. The text is redacted here, so nothing unredacted is ever stored.
pub fn record(level: Level, source: &str, job: Option<i64>, text: &str) {
    let line = Line { at_ms: now_ms(), level, source: source.to_string(), text: redact(text), job };
    if let Ok(mut lines) = buffer().lock() {
        push(&mut lines, line);
    }
    RECORDED.fetch_add(1, Ordering::Relaxed);
}

fn push(lines: &mut VecDeque<Line>, line: Line) {
    while lines.len() >= CAPACITY {
        lines.pop_front();
    }
    lines.push_back(line);
}

pub fn error(source: &str, job: Option<i64>, text: &str) {
    record(Level::Error, source, job, text);
}

pub fn info(source: &str, job: Option<i64>, text: &str) {
    record(Level::Info, source, job, text);
}

/// The newest `limit` lines, oldest first.
pub fn lines(limit: usize) -> Vec<Line> {
    let Ok(lines) = buffer().lock() else { return vec![] };
    lines.iter().skip(lines.len().saturating_sub(limit)).cloned().collect()
}

/// The lines about one job, oldest first.
pub fn lines_for_job(job: i64) -> Vec<Line> {
    let Ok(lines) = buffer().lock() else { return vec![] };
    lines.iter().filter(|l| l.job == Some(job)).cloned().collect()
}

/// The lines one part of the app wrote ("connection", "sync", …), oldest first.
pub fn lines_from(source: &str) -> Vec<Line> {
    let Ok(lines) = buffer().lock() else { return vec![] };
    lines.iter().filter(|l| l.source == source).cloned().collect()
}

pub fn clear() {
    if let Ok(mut lines) = buffer().lock() {
        lines.clear();
    }
    RECORDED.fetch_add(1, Ordering::Relaxed);
}

pub fn as_text(lines: &[Line]) -> String {
    lines.iter().map(Line::render).collect::<Vec<_>>().join("\n")
}

// ---------------------------------------------------------------------------
// Redaction
// ---------------------------------------------------------------------------

pub const REMOVED: &str = "[removed]";

struct Rules {
    pem: Regex,
    header: Regex,
    bearer: Regex,
    url: Regex,
    pair: Regex,
    json_pair: Regex,
    aws_key: Regex,
    long_value: Regex,
}

fn rules() -> &'static Rules {
    static RULES: OnceLock<Rules> = OnceLock::new();
    RULES.get_or_init(|| {
        // Names whose values are secrets, wherever they appear.
        let names = r"(?:pass(?:word|wd|phrase)?|pwd|secret(?:[-_ ]?(?:access[-_ ]?)?key)?|(?:access|api|private|secret|session|auth|refresh|id)[-_ ]?(?:key|token)(?:[-_ ]?id)?|token|signature|sig|credential|x-amz-[a-z-]+|authorization|auth|cookie|set-cookie|session(?:id)?|otp|code)";
        let make = |pattern: &str| Regex::new(pattern).expect("a fixed pattern");
        Rules {
            pem: make(r"(?s)-----BEGIN [A-Z0-9 ]+-----.*?(?:-----END [A-Z0-9 ]+-----|\z)"),
            // A header line: everything after the name goes.
            header: make(r"(?im)\b((?:proxy-)?authorization|cookie|set-cookie|x-api-key|x-auth-token|x-amz-security-token)\s*[:=]\s*[^\r\n]*"),
            bearer: make(r"(?i)\b(bearer|basic|digest)\s+[A-Za-z0-9+/=._~-]{6,}"),
            // scheme://user:password@host/path?query#fragment
            url: make(r"(?i)\b([a-z][a-z0-9+.-]*://)(?:([^\s/@:?#]*)(?::[^\s/@?#]*)?@)?([^\s?#]*)(\?[^\s#]*)?(#\S*)?"),
            pair: make(&format!(r#"(?i)(^|[\s,;&?({{\['"])({names})(["']?\s*[=:]\s*)("[^"]*"|'[^']*'|[^\s,;&)}}\]]+)"#)),
            json_pair: make(&format!(r#"(?i)("{names}"\s*:\s*)("(?:[^"\\]|\\.)*"|[^\s,}}]+)"#)),
            aws_key: make(r"\b(?:AKIA|ASIA|AIDA|AROA)[0-9A-Z]{16}\b"),
            // Anything that looks like key material: 32 or more characters of base64 or hex.
            long_value: make(r"[A-Za-z0-9+/_-]{32,}={0,2}"),
        }
    })
}

/// Remove what must not be shown or copied: passwords, keys, tokens, cookies,
/// the query strings of links (they carry signatures), and the password part
/// of `user:password@host`. What remains says what happened.
pub fn redact(text: &str) -> String {
    let rules = rules();
    let text = rules.pem.replace_all(text, REMOVED);
    let text = rules.header.replace_all(&text, |c: &regex::Captures| format!("{}: {REMOVED}", &c[1]));
    let text = rules.bearer.replace_all(&text, |c: &regex::Captures| format!("{} {REMOVED}", &c[1]));
    let text = rules.url.replace_all(&text, |c: &regex::Captures| {
        let user = c.get(2).map(|u| u.as_str()).filter(|u| !u.is_empty());
        let mut out = c[1].to_string();
        if c.get(0).is_some_and(|m| m.as_str()[c[1].len()..].contains('@')) && c.get(2).is_some() {
            out.push_str(user.unwrap_or(""));
            out.push_str(&format!(":{REMOVED}@"));
        }
        out.push_str(&c[3]);
        if c.get(4).is_some() {
            out.push_str(&format!("?{REMOVED}"));
        }
        if c.get(5).is_some() {
            out.push_str(&format!("#{REMOVED}"));
        }
        out
    });
    let text = rules.json_pair.replace_all(&text, |c: &regex::Captures| format!("{}\"{REMOVED}\"", &c[1]));
    let text = rules.pair.replace_all(&text, |c: &regex::Captures| {
        // Already removed by an earlier rule.
        if c[4].starts_with("[removed") {
            return c[0].to_string();
        }
        format!("{}{}{}{REMOVED}", &c[1], &c[2], &c[3])
    });
    let text = rules.aws_key.replace_all(&text, REMOVED);
    let text = rules.long_value.replace_all(&text, |c: &regex::Captures| {
        let value = &c[0];
        // A long path segment or word is not a key: keys mix letters and digits.
        let digits = value.chars().filter(char::is_ascii_digit).count();
        let letters = value.chars().filter(char::is_ascii_alphabetic).count();
        if digits >= 4 && letters >= 4 { REMOVED.to_string() } else { value.to_string() }
    });
    text.into_owned()
}

// ---------------------------------------------------------------------------
// `tracing` output
// ---------------------------------------------------------------------------

/// Collects `tracing` events into the log: everything from this project's
/// crates at debug level and above, warnings and errors from the rest.
pub struct Collector {
    next_span: AtomicU64,
}

impl Collector {
    pub fn new() -> Self {
        Self { next_span: AtomicU64::new(1) }
    }
}

fn ours(target: &str) -> bool {
    target.starts_with("ls_") || target.starts_with("lumiere") || target.starts_with("lsync")
}

struct Fields(String);

impl tracing::field::Visit for Fields {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        use std::fmt::Write as _;
        if !self.0.is_empty() {
            self.0.push(' ');
        }
        if field.name() == "message" {
            let _ = write!(self.0, "{value:?}");
        } else {
            let _ = write!(self.0, "{}={value:?}", field.name());
        }
    }
}

impl tracing::Subscriber for Collector {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        let level = *metadata.level();
        if ours(metadata.target()) { level <= tracing::Level::DEBUG } else { level <= tracing::Level::WARN }
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(self.next_span.fetch_add(1, Ordering::Relaxed).max(1))
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        let metadata = event.metadata();
        let level = match *metadata.level() {
            tracing::Level::ERROR => Level::Error,
            tracing::Level::WARN => Level::Warning,
            tracing::Level::INFO => Level::Info,
            _ => Level::Debug,
        };
        let mut fields = Fields(String::new());
        event.record(&mut fields);
        let source = metadata.target().split("::").next().unwrap_or("app");
        record(level, source, None, &fields.0);
    }

    fn enter(&self, _: &tracing::span::Id) {}

    fn exit(&self, _: &tracing::span::Id) {}
}

/// Send the `tracing` output of the whole process into the log. Called once by the real app.
pub fn collect_tracing() {
    let _ = tracing::subscriber::set_global_default(Collector::new());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gone(redacted: &str, secrets: &[&str]) {
        for secret in secrets {
            assert!(!redacted.contains(secret), "{secret:?} is still in {redacted:?}");
        }
    }

    #[test]
    fn links_keep_where_but_not_how() {
        let r = redact(
            "GET https://bucket.s3.example.com/videos/a%20b.mp4?X-Amz-Signature=abc123def&X-Amz-Credential=AKIAIOSFODNN7EXAMPLE#frag failed: 403",
        );
        assert_eq!(r, "GET https://bucket.s3.example.com/videos/a%20b.mp4?[removed]#[removed] failed: 403");
        let r = redact("could not connect to sftp://anna:hunter2@files.example.com:2222/home/anna");
        assert_eq!(r, "could not connect to sftp://anna:[removed]@files.example.com:2222/home/anna");
        gone(&redact("ftp://:p%40ss@host/x"), &["p%40ss"]);
        gone(&redact("https://user@host/x?token=1"), &["token=1"]);
        // A link without secrets is left as it is.
        assert_eq!(
            redact("listing https://example.com/pub/files/ took 3 s"),
            "listing https://example.com/pub/files/ took 3 s"
        );
        // Several links on one line.
        let r = redact("redirect http://a.example/x?sig=1 -> http://b.example/y?sig=2");
        assert_eq!(r, "redirect http://a.example/x?[removed] -> http://b.example/y?[removed]");
    }

    #[test]
    fn named_secrets_lose_their_values() {
        for (input, secrets) in [
            ("login failed: password=hunter2 user=anna", vec!["hunter2"]),
            ("password: \"correct horse battery\" was refused", vec!["correct horse battery"]),
            ("PASSWORD='p w'", vec!["p w"]),
            ("secret_key=wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY region=eu", vec!["wJalrXUtnFEMI"]),
            ("access_key_id: AKIAIOSFODNN7EXAMPLE", vec!["AKIAIOSFODNN7EXAMPLE"]),
            ("api-key=abc-123;next=1", vec!["abc-123"]),
            ("{\"token\":\"eyJhbGciOi.payload.sig\",\"name\":\"x\"}", vec!["eyJhbGciOi", "payload.sig"]),
            ("{ \"refresh_token\" : \"r\\\"q\" }", vec!["r\\\"q"]),
            ("passphrase = open sesame", vec!["open"]),
            ("otp=123456", vec!["123456"]),
            ("(token=abc)", vec!["abc"]),
            ("session=deadbeef", vec!["deadbeef"]),
        ] {
            let r = redact(input);
            gone(&r, &secrets);
            assert!(r.contains(REMOVED), "{r:?}");
        }
        // The name stays, so the line still says what it was about.
        assert_eq!(redact("password=hunter2 user=anna"), "password=[removed] user=anna");
        // Words that merely contain a name are not touched.
        assert_eq!(redact("the keyboard and the passage are fine"), "the keyboard and the passage are fine");
        assert_eq!(redact("author: anna"), "author: anna");
    }

    #[test]
    fn headers_and_cookies_go_entirely() {
        let r = redact("> Authorization: Bearer abc.def.ghi\n> Cookie: sid=1; theme=dark\n> Accept: */*");
        assert_eq!(r, "> Authorization: [removed]\n> Cookie: [removed]\n> Accept: */*");
        gone(&redact("Set-Cookie: id=a3fWa; Expires=Thu, 21 Oct 2027 07:28:00 GMT; Secure"), &["a3fWa", "Expires"]);
        gone(&redact("sent Bearer abcdef123456 to the server"), &["abcdef123456"]);
        gone(&redact("Proxy-Authorization: Basic dXNlcjpwYXNz"), &["dXNlcjpwYXNz"]);
        gone(&redact("x-amz-security-token=FQoGZXIvYXdzEJr"), &["FQoGZXIvYXdzEJr"]);
    }

    #[test]
    fn key_material_goes_even_without_a_name() {
        let pem = "key was:\n-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAAA\nAAAA\n-----END OPENSSH PRIVATE KEY-----\ndone";
        assert_eq!(redact(pem), "key was:\n[removed]\ndone");
        // A block that was cut off still goes, to its end.
        gone(&redact("-----BEGIN RSA PRIVATE KEY-----\nMIIEow"), &["MIIEow"]);
        gone(&redact("got 9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08 back"), &["9f86d081"]);
        gone(&redact("used AKIAIOSFODNN7EXAMPLE"), &["AKIAIOSFODNN7EXAMPLE"]);
        // Long names and paths are not key material.
        let path = "C:/Users/anna/Documents/a_very_long_folder_name_without_any_numbers_in_it/file.txt";
        assert_eq!(redact(path), path);
        assert_eq!(redact(""), "");
        assert_eq!(redact("copied 12 files, 3.4 GiB"), "copied 12 files, 3.4 GiB");
    }

    #[test]
    fn nasty_inputs_do_not_break_it() {
        for input in [
            "password=",
            "=====",
            "://",
            "a://b:c@",
            "?????",
            "token token token",
            "\"password\":",
            "ünïcödé pässwörd=ü",
            "\0\0password=x\0",
            &"a".repeat(100_000),
            &"password=x ".repeat(5_000),
        ] {
            let _ = redact(input);
        }
        // Redacting twice changes nothing more.
        let once = redact("https://u:p@h/x?a=1 password=q Authorization: Bearer zzzzzzzz");
        assert_eq!(redact(&once), once);
        gone(&once, &["u:p@", "a=1", "=q", "zzzzzzzz"]);
    }

    #[test]
    fn lines_are_stored_redacted_and_found_by_job() {
        let job = 987_654_321;
        record(
            Level::Error,
            "queue",
            Some(job),
            "upload to https://h.example/x?sig=topsecretvalue failed: password=abc",
        );
        info("queue", Some(job), "retrying");
        let found = lines_for_job(job);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].text, "upload to https://h.example/x?[removed] failed: password=[removed]");
        assert_eq!(found[0].level, Level::Error);
        let text = as_text(&found);
        assert!(text.contains("error   queue job 987654321: upload to"), "{text}");
        assert!(text.contains("info    queue job 987654321: retrying"), "{text}");
        assert!(lines(CAPACITY).iter().any(|l| l.job == Some(job)));
        assert!(recorded() >= 2);
    }

    #[test]
    fn tracing_output_is_collected_and_redacted() {
        let marker = "marker-for-the-tracing-test";
        tracing::subscriber::with_default(Collector::new(), || {
            tracing::debug!(target: "ls_backends::http", attempt = 2, "{marker} GET https://h.example/f?X-Amz-Signature=abcdef");
            tracing::debug!(target: "hyper::client", "{marker} noisy detail");
            tracing::warn!(target: "hyper::client", "{marker} connection reset");
            let span = tracing::info_span!(target: "ls_engine", "job", id = 3);
            let _entered = span.enter();
            tracing::error!(target: "ls_engine::exec", password = "hunter2", "{marker} failed");
        });
        let seen: Vec<Line> = lines(CAPACITY).into_iter().filter(|l| l.text.contains(marker)).collect();
        let texts: Vec<&str> = seen.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(seen.len(), 3, "{texts:?}");
        assert_eq!(seen[0].source, "ls_backends");
        assert_eq!(seen[0].level, Level::Debug);
        assert!(seen[0].text.ends_with("GET https://h.example/f?[removed] attempt=2"), "{texts:?}");
        assert_eq!((seen[1].source.as_str(), seen[1].level), ("hyper", Level::Warning));
        assert_eq!(seen[2].level, Level::Error);
        assert!(!seen[2].text.contains("hunter2"), "{texts:?}");
    }

    #[test]
    fn the_oldest_lines_are_dropped() {
        let mut kept = VecDeque::new();
        for n in 0..CAPACITY + 50 {
            let line =
                Line { at_ms: 0, level: Level::Debug, source: "test".into(), text: format!("line {n}"), job: None };
            push(&mut kept, line);
        }
        assert_eq!(kept.len(), CAPACITY);
        assert_eq!(kept.front().unwrap().text, "line 50");
        assert_eq!(kept.back().unwrap().text, format!("line {}", CAPACITY + 49));
    }
}
