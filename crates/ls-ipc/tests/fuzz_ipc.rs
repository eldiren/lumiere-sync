//! Fuzz-style tests for the local command channel (spec §12.2, ARCH-5).
//!
//! Any local process can connect to the socket or pipe. Whatever it sends:
//! the owning process never panics, a connection that has not shown the token
//! gets no answer and has no effect, and one that has shown it gets exactly
//! one answer per line.
//!
//! Default run: about 150 connections per property. Long run:
//! `cargo test -p ls-ipc --test fuzz_ipc -- --ignored`

use interprocess::local_socket::tokio::{Stream, prelude::*};
use interprocess::local_socket::{GenericFilePath, GenericNamespaced, ToFsName, ToNsName};
use ls_config::Paths;
use ls_engine::{Dest, Engine, EngineSettings, JobSpec, Journal, Location, MapResolver};
use ls_ipc::*;
use ls_testkit::MemBackend;
use proptest::prelude::*;
use proptest::strategy::ValueTree;
use proptest::test_runner::{Config, TestRunner};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Panics anywhere in the process, including in tasks the runtime would swallow.
static PANICS: AtomicUsize = AtomicUsize::new(0);

fn count_panics() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            PANICS.fetch_add(1, Ordering::SeqCst);
            previous(info);
        }));
    });
}

#[derive(Default)]
struct Watching {
    shown: AtomicUsize,
    reloaded: AtomicUsize,
}

impl Host for Watching {
    fn show(&self) {
        self.shown.fetch_add(1, Ordering::SeqCst);
    }
    fn settings_changed(&self) {
        self.reloaded.fetch_add(1, Ordering::SeqCst);
    }
}

struct Owner {
    _dir: tempfile::TempDir,
    paths: Paths,
    session: Session,
    host: Arc<Watching>,
    token: String,
}

async fn owner() -> Owner {
    count_panics();
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::under(dir.path().to_path_buf());
    let (a, b) = (MemBackend::posix("a"), MemBackend::posix("b"));
    let host = Arc::new(Watching::default());
    let session = Session::open(&paths, host.clone(), || {
        let r = MapResolver::new().with("a", a.arc()).with("b", b.arc());
        Engine::open(Journal::open(&paths.journal_file())?, Arc::new(r), EngineSettings::default())
    })
    .await
    .unwrap();
    let token = std::fs::read_to_string(paths.state_dir.join("ipc.token")).unwrap();
    assert_eq!(token.len(), 32);
    Owner { _dir: dir, paths, session, host, token }
}

async fn connect(paths: &Paths) -> Stream {
    let name = if cfg!(windows) {
        paths.ipc_name().to_ns_name::<GenericNamespaced>().unwrap()
    } else {
        paths.state_dir.join("ipc.sock").to_fs_name::<GenericFilePath>().unwrap()
    };
    Stream::connect(name).await.expect("the owner is listening")
}

/// Send `bytes`, then read until the owner closes the connection.
/// Returns what came back, or `None` if it was still open after `wait`.
async fn send_and_drain(paths: &Paths, bytes: &[u8], wait: Duration) -> Option<Vec<u8>> {
    let mut conn = connect(paths).await;
    // The owner may close while we are still writing; that is an answer too.
    let _ = conn.write_all(bytes).await;
    let _ = conn.flush().await;
    let mut got = Vec::new();
    let mut buf = [0u8; 4096];
    let deadline = Instant::now() + wait;
    loop {
        match tokio::time::timeout_at(deadline.into(), conn.read(&mut buf)).await {
            Err(_) => return None,
            Ok(Ok(0)) | Ok(Err(_)) => return Some(got),
            Ok(Ok(n)) => got.extend_from_slice(&buf[..n]),
        }
    }
}

fn samples<S: Strategy>(strategy: S, n: usize) -> Vec<S::Value> {
    let mut runner = TestRunner::new(Config::default());
    (0..n).map(|_| strategy.new_tree(&mut runner).unwrap().current()).collect()
}

const COMMANDS: &[&str] = &[
    r#"{"id":1,"cmd":"show"}"#,
    r#"{"id":2,"cmd":"settings-changed"}"#,
    r#"{"id":3,"cmd":"clear-finished"}"#,
    r#"{"id":4,"cmd":"jobs"}"#,
    r#"{"id":5,"cmd":"ping"}"#,
    r#"{"id":6,"cmd":"subscribe"}"#,
    r#"{"id":7,"cmd":{"add-download":{"url":{"url":"http://127.0.0.1:9/x.bin"},"dir":null}}}"#,
    r#"{"id":8,"cmd":{"cancel":{"id":1}}}"#,
];

/// First lines that are not the token, however close they come.
fn wrong_hello(token: String) -> impl Strategy<Value = Vec<u8>> {
    let t = token;
    let near = prop_oneof![
        Just(String::new()),
        Just(t[..31].to_string()),
        Just(format!("{t}0")),
        Just(format!(" {t}")),
        Just(format!("{t} ")),
        Just(t.to_uppercase().replace(char::is_numeric, "A")),
        Just(t.chars().rev().collect::<String>() + "x"),
        Just("0".repeat(32)),
        Just("%".to_string()),
        "[0-9a-f]{32}".prop_filter("not the token itself", {
            let t = t.clone();
            move |s| *s != t
        }),
        any::<String>().prop_map(|s| s.replace(['\n', '\r'], "")),
    ];
    let line = {
        let t = t.clone();
        prop_oneof![
            4 => near.prop_map(|n| serde_json::json!({ "hello": n }).to_string()),
            1 => Just(format!("{{\"hello\":[\"{t}\"]}}")),
            1 => Just(format!("{{\"Hello\":\"{t}\"}}")),
            1 => Just(format!("{{\"hello\":\"{t}\",\"hello\":\"x\"}}")),
            1 => Just(format!("{{\"hello\":{{\"hello\":\"{t}\"}}}}")),
            1 => Just(format!("[{{\"hello\":\"{t}\"}}]")),
            1 => Just(format!("\"{t}\"")),
            1 => Just(format!("{{\"hello\":\"{t}\"")),
            1 => Just(format!("{{\"hello\":\"{t}\"}} trailing")),
            1 => Just(format!("\u{feff}{{\"hello\":\"{t}\"}}")),
            1 => Just("{\"hello\":null}".to_string()),
            1 => Just("{\"hello\":1}".to_string()),
            1 => Just("{}".to_string()),
            1 => Just("null".to_string()),
            1 => Just("[".repeat(3000)),
            1 => Just(String::new()),
            1 => proptest::sample::select(COMMANDS).prop_map(str::to_string),
            2 => any::<String>().prop_map(|s| s.replace(['\n', '\r'], "")),
        ]
    };
    let tail = {
        let t = t.clone();
        proptest::collection::vec(
            prop_oneof![
                4 => proptest::sample::select(COMMANDS).prop_map(str::to_string),
                // The right token on any line but the first is too late.
                1 => Just(serde_json::json!({ "hello": t }).to_string()),
            ],
            0..4,
        )
    };
    prop_oneof![
        6 => (line, tail).prop_map(|(first, rest)| {
            let mut all = vec![first];
            all.extend(rest);
            (all.join("\n") + "\n").into_bytes()
        }),
        // Raw bytes, with a line break so the owner need not wait for one.
        2 => proptest::collection::vec(any::<u8>(), 0..300).prop_map(|mut b| {
            b.push(b'\n');
            b
        }),
    ]
}

async fn unauthenticated(cases: usize) {
    let o = owner().await;
    for bytes in samples(wrong_hello(o.token.clone()), cases) {
        let shown = String::from_utf8_lossy(&bytes).into_owned();
        let got = send_and_drain(&o.paths, &bytes, Duration::from_secs(4)).await;
        assert_eq!(got.as_deref(), Some(&[][..]), "without the token the owner must close silently; sent {shown:?}");
    }
    // Nothing that was sent had any effect.
    assert_eq!(o.host.shown.load(Ordering::SeqCst), 0, "a command ran without the token");
    assert_eq!(o.host.reloaded.load(Ordering::SeqCst), 0, "a command ran without the token");
    assert!(o.session.jobs().await.unwrap().is_empty(), "a job was added without the token");
    assert_eq!(PANICS.load(Ordering::SeqCst), 0, "the owner panicked");
    // And the owner still answers those who have it.
    let client = Client::connect(&o.paths).await.unwrap().expect("the owner is still there");
    assert!(matches!(client.call(Command::Ping).await.unwrap(), Reply::Pong { .. }));
    drop(client);
    o.session.close(true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn without_the_token_nothing_is_answered_or_done() {
    unauthenticated(150).await;
}

fn number() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("0".to_string()),
        Just("1".to_string()),
        Just("-1".to_string()),
        Just("999".to_string()),
        Just("9223372036854775807".to_string()),
        Just("-9223372036854775808".to_string()),
        Just("18446744073709551615".to_string()),
        Just("18446744073709551616".to_string()),
        Just("1.5".to_string()),
        Just("1e30".to_string()),
        Just("null".to_string()),
        Just("\"1\"".to_string()),
        any::<i64>().prop_map(|n| n.to_string()),
    ]
}

/// Lines for a connection that has shown the token: well-formed commands with
/// hostile numbers, commands with the wrong shape, and text that is not JSON.
/// None of them starts a transfer.
fn request_line() -> impl Strategy<Value = String> {
    let cmd = prop_oneof![
        Just("\"ping\"".to_string()),
        Just("\"jobs\"".to_string()),
        Just("\"questions\"".to_string()),
        Just("\"clear-finished\"".to_string()),
        Just("\"subscribe\"".to_string()),
        Just("\"no-such-command\"".to_string()),
        Just("\"submit\"".to_string()),
        Just("{\"submit\":{}}".to_string()),
        Just("{\"submit\":{\"spec\":null}}".to_string()),
        Just("{\"add-download\":{\"url\":{\"url\":\"file:///etc/passwd\"},\"dir\":null}}".to_string()),
        Just("{\"add-download\":{\"url\":{\"url\":\"javascript:alert(1)\"},\"dir\":\"..\"}}".to_string()),
        Just("{\"add-download\":{\"url\":{},\"dir\":null}}".to_string()),
        Just("{\"renew-link\":{\"id\":1,\"url\":{\"url\":\"http://127.0.0.1:9/x\"}}}".to_string()),
        (
            prop_oneof![
                Just("job"),
                Just("pause"),
                Just("resume"),
                Just("cancel"),
                Just("retry"),
                Just("remove"),
                Just("roll-back")
            ],
            number()
        )
            .prop_map(|(c, n)| format!("{{\"{c}\":{{\"id\":{n}}}}}")),
        (number(), number(), number())
            .prop_map(|(j, o, l)| format!("{{\"items\":{{\"job\":{j},\"offset\":{o},\"limit\":{l}}}}}")),
        (number(), number()).prop_map(|(j, l)| format!("{{\"failed-items\":{{\"job\":{j},\"limit\":{l}}}}}")),
        (number(), number()).prop_map(|(a, b)| format!("{{\"reorder\":{{\"id\":{a},\"before\":{b}}}}}")),
        (number(), number()).prop_map(|(a, b)| format!("{{\"set-job-limit\":{{\"id\":{a},\"bps\":{b}}}}}")),
        (
            number(),
            prop_oneof![
                Just("\"resume\""),
                Just("\"roll-back\""),
                Just("\"cancel\""),
                Just("{}"),
                Just("\"x\""),
                Just("null")
            ]
        )
            .prop_map(|(q, a)| format!("{{\"answer\":{{\"question\":{q},\"answer\":{a}}}}}")),
    ];
    prop_oneof![
        6 => (number(), cmd).prop_map(|(id, c)| format!("{{\"id\":{id},\"cmd\":{c}}}")),
        1 => Just("{\"id\":1}".to_string()),
        1 => Just("{\"cmd\":\"ping\"}".to_string()),
        1 => Just("[".repeat(2000)),
        1 => Just(format!("{{\"id\":1,\"cmd\":{}\"ping\"{}}}", "[".repeat(200), "]".repeat(200))),
        1 => Just("{\"id\":1,\"cmd\":\"ping\"} {\"id\":2,\"cmd\":\"ping\"}".to_string()),
        2 => any::<String>().prop_map(|s| s.replace(['\n', '\r'], "")),
        1 => "[{}\\[\\]\":,a-z0-9 ]{0,40}",
    ]
}

/// One connection: the token, `lines`, then a ping to mark the end.
/// Returns the answers to `lines`.
async fn talk(o: &Owner, lines: &[String]) -> Vec<serde_json::Value> {
    const MARK: u64 = 4_242_424_242;
    let mut conn = connect(&o.paths).await;
    let mut text = serde_json::json!({ "hello": o.token }).to_string() + "\n";
    for l in lines {
        text.push_str(l);
        text.push('\n');
    }
    text.push_str(&format!("{{\"id\":{MARK},\"cmd\":\"ping\"}}\n"));
    conn.write_all(text.as_bytes()).await.unwrap();
    let mut got = Vec::new();
    let mut buf = [0u8; 8192];
    let mut answers = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let n = tokio::time::timeout_at(deadline.into(), conn.read(&mut buf))
            .await
            .unwrap_or_else(|_| panic!("the owner stopped answering after {lines:?}"))
            .unwrap_or(0);
        assert!(n > 0, "the owner closed an authenticated connection after {lines:?}");
        got.extend_from_slice(&buf[..n]);
        while let Some(end) = got.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = got.drain(..=end).collect();
            let v: serde_json::Value = serde_json::from_slice(&line).expect("every answer is one JSON document");
            if v.get("event").is_some() {
                continue;
            }
            if v.get("id").and_then(|i| i.as_u64()) == Some(MARK) && v.get("ok").is_some() {
                return answers;
            }
            answers.push(v);
        }
    }
}

async fn authenticated(cases: usize) {
    let o = owner().await;
    for lines in samples(proptest::collection::vec(request_line(), 0..6), cases) {
        let answers = talk(&o, &lines).await;
        let expected = lines.iter().filter(|l| !l.trim().is_empty()).count();
        assert_eq!(answers.len(), expected, "one answer per line; sent {lines:?}, got {answers:?}");
        for a in &answers {
            let (ok, err) = (a.get("ok").is_some(), a.get("err").is_some());
            assert!(ok != err, "an answer is either a result or an error: {a}");
            if let Some(e) = a.get("err") {
                assert!(e["message"].as_str().is_some_and(|m| !m.is_empty()), "{a}");
            }
        }
    }
    assert_eq!(PANICS.load(Ordering::SeqCst), 0, "the owner panicked");
    // No line above may have started anything.
    assert!(o.session.jobs().await.unwrap().is_empty(), "a job was created");
    o.session.close(true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn with_the_token_every_line_gets_one_answer() {
    authenticated(150).await;
}

/// Bytes that are not text end the connection; they do not end the owner.
#[tokio::test(flavor = "multi_thread")]
async fn bytes_that_are_not_text_end_only_that_connection() {
    let o = owner().await;
    for junk in samples(proptest::collection::vec(any::<u8>(), 1..200), 60) {
        let mut bytes = (serde_json::json!({ "hello": o.token }).to_string() + "\n").into_bytes();
        bytes.extend_from_slice(&junk);
        bytes.extend_from_slice(b"\n");
        let mut conn = connect(&o.paths).await;
        let _ = conn.write_all(&bytes).await;
        drop(conn);
    }
    assert!(talk(&o, &[]).await.is_empty());
    assert_eq!(PANICS.load(Ordering::SeqCst), 0, "the owner panicked");
    o.session.close(true).await;
}

/// A path that climbs out of its place is refused when a job is submitted,
/// not stored for later.
#[tokio::test(flavor = "multi_thread")]
async fn submitted_paths_are_validated() {
    let o = owner().await;
    let good = JobSpec::copy(
        vec![Location::new("a", ls_testkit::vp("in/f.bin"))],
        Dest::Into(Location::new("b", ls_testkit::vp("out"))),
    );
    let good = serde_json::to_string(&good).unwrap();
    assert!(good.contains("in/f.bin") && good.contains("\"out\""));
    for (from, to) in [
        ("in/f.bin", "../../f.bin"),
        ("in/f.bin", "in/../../f.bin"),
        ("\"out\"", "\"../out\""),
        ("\"out\"", "\"a/../..\""),
    ] {
        let line = format!("{{\"id\":1,\"cmd\":{{\"submit\":{{\"spec\":{}}}}}}}", good.replace(from, to));
        let answers = talk(&o, &[line]).await;
        assert!(answers[0].get("err").is_some(), "a path with '..' was accepted: {}", answers[0]);
    }
    assert!(o.session.jobs().await.unwrap().is_empty());
    o.session.close(true).await;
}

/// Failing case found while writing these tests: a first line without an end
/// was collected without limit for five seconds. Now the owner hangs up once
/// more than a few kilobytes arrive with no line break.
#[tokio::test(flavor = "multi_thread")]
async fn regression_an_endless_first_line_is_cut_off() {
    let o = owner().await;
    let started = Instant::now();
    let flood = vec![b'a'; 4 << 20];
    let got = send_and_drain(&o.paths, &flood, Duration::from_secs(3)).await;
    assert_eq!(got.as_deref(), Some(&[][..]), "the owner kept reading a first line of 4 MiB");
    assert!(started.elapsed() < Duration::from_secs(3));
    // The token far down a long first line does not count either.
    let mut late = vec![b' '; 8192];
    late.extend_from_slice(serde_json::json!({ "hello": o.token }).to_string().as_bytes());
    late.extend_from_slice(b"\n{\"id\":1,\"cmd\":\"show\"}\n");
    assert_eq!(send_and_drain(&o.paths, &late, Duration::from_secs(3)).await.as_deref(), Some(&[][..]));
    assert_eq!(o.host.shown.load(Ordering::SeqCst), 0);
    // A normal greeting, padded but short, is still accepted.
    assert!(talk(&o, &["{\"id\":1,\"cmd\":\"show\"}".to_string()]).await[0].get("ok").is_some());
    assert_eq!(o.host.shown.load(Ordering::SeqCst), 1);
    o.session.close(true).await;
}

/// After the hello a request line used to be read whole, however long: one
/// client with the token could make the owner hold any amount of memory. Now
/// a line over the limit is refused, skipped and not carried out, and the
/// connection goes on.
#[tokio::test(flavor = "multi_thread")]
async fn regression_an_over_long_request_is_refused_and_the_connection_lives() {
    let o = owner().await;
    // A well-formed request, padded past the limit.
    let mut long = String::with_capacity(ls_ipc::MAX_REQUEST_BYTES + 64);
    long.push_str("{\"id\":7,\"cmd\":\"show\"");
    long.extend(std::iter::repeat_n(' ', ls_ipc::MAX_REQUEST_BYTES));
    long.push('}');
    let answers = talk(&o, &[long, "{\"id\":8,\"cmd\":\"show\"}".to_string()]).await;
    assert_eq!(answers.len(), 2, "{answers:?}");
    let refusal = answers[0]["err"]["message"].as_str().unwrap_or_default();
    assert!(refusal.contains("longer than 16 MiB"), "{:?}", answers[0]);
    assert!(answers[0].get("ok").is_none());
    assert_eq!(answers[1]["id"], 8);
    assert!(answers[1].get("ok").is_some(), "{:?}", answers[1]);
    assert_eq!(o.host.shown.load(Ordering::SeqCst), 1, "the over-long request was carried out");
    // A line just under the limit is still a request.
    let mut under = String::from("{\"id\":9,\"cmd\":\"show\"");
    under.extend(std::iter::repeat_n(' ', ls_ipc::MAX_REQUEST_BYTES - 100));
    under.push('}');
    assert!(talk(&o, &[under]).await[0].get("ok").is_some());
    assert_eq!(o.host.shown.load(Ordering::SeqCst), 2);
    o.session.close(true).await;
}

/// A client that connects and says nothing is dropped after the grace period.
#[tokio::test(flavor = "multi_thread")]
async fn a_silent_client_is_dropped() {
    let o = owner().await;
    let got = send_and_drain(&o.paths, b"{\"hello\":\"", Duration::from_secs(9)).await;
    assert_eq!(got.as_deref(), Some(&[][..]));
    o.session.close(true).await;
}

/// Long run: `cargo test -p ls-ipc --test fuzz_ipc -- --ignored`
#[tokio::test(flavor = "multi_thread")]
#[ignore = "long run: 50,000 connections without the token and 50,000 with it"]
async fn long_run_50k() {
    unauthenticated(50_000).await;
    authenticated(50_000).await;
}
