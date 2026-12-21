//! Property tests for the native-messaging host: the frame it reads from the
//! browser and the request inside it. Whatever arrives, the host does not
//! panic, does not read more than its limit, and passes on only http(s)
//! links with headers that cannot break or redirect the request.
//!
//! Default run: a few hundred cases. Long run:
//! `cargo test -p ls-cli --bin lsync-native-host fuzz -- --ignored`

use super::*;
use proptest::prelude::*;
use proptest::test_runner::{Config, TestCaseError, TestRunner};

type Check = Result<(), TestCaseError>;

/// Counts what the host takes from its input.
struct Counting<'a> {
    data: &'a [u8],
    taken: usize,
}

impl Read for Counting<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = buf.len().min(self.data.len() - self.taken);
        buf[..n].copy_from_slice(&self.data[self.taken..self.taken + n]);
        self.taken += n;
        Ok(n)
    }
}

fn frame(body: &[u8]) -> Vec<u8> {
    let mut out = (body.len() as u32).to_ne_bytes().to_vec();
    out.extend_from_slice(body);
    out
}

fn frame_case(bytes: &[u8]) -> Check {
    let mut input = Counting { data: bytes, taken: 0 };
    let got = read_frame(&mut input);
    let declared = bytes.get(..4).map(|b| u32::from_ne_bytes([b[0], b[1], b[2], b[3]]) as usize);
    match (&got, declared) {
        (Some(v), Some(len)) => {
            prop_assert!(len > 0 && len <= MAX_REQUEST);
            prop_assert_eq!(input.taken, 4 + len, "the host read past its frame");
            let body: Value = serde_json::from_slice(&bytes[4..4 + len]).unwrap();
            prop_assert_eq!(v, &body);
        }
        (Some(_), None) => return Err(TestCaseError::fail("a request came out of fewer than four bytes")),
        (None, Some(len)) if len == 0 || len > MAX_REQUEST => {
            prop_assert_eq!(input.taken, 4, "an oversized or empty frame must not be read at all");
        }
        (None, _) => prop_assert!(input.taken <= bytes.len()),
    }
    Ok(())
}

fn frames() -> impl Strategy<Value = Vec<u8>> {
    let json = prop_oneof![
        Just("{\"type\":\"ping\"}".to_string()),
        Just("{\"type\":\"download\",\"url\":\"https://example.org/a.zip\"}".to_string()),
        Just("[".repeat(5000)),
        Just("".to_string()),
        Just("nul".to_string()),
        any::<String>(),
    ];
    prop_oneof![
        // A length that tells the truth.
        3 => json.clone().prop_map(|j| frame(j.as_bytes())),
        // A length that does not.
        3 => (any::<u32>(), json).prop_map(|(len, j)| {
            let mut out = len.to_ne_bytes().to_vec();
            out.extend_from_slice(j.as_bytes());
            out
        }),
        1 => (0u32..64, proptest::collection::vec(any::<u8>(), 0..64)).prop_map(|(len, body)| {
            let mut out = len.to_ne_bytes().to_vec();
            out.extend_from_slice(&body);
            out
        }),
        2 => proptest::collection::vec(any::<u8>(), 0..200),
    ]
}

fn text() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("https://example.org/file.zip".to_string()),
        Just("HTTP://EXAMPLE.org/".to_string()),
        Just("  https://example.org/padded  ".to_string()),
        Just("http://".to_string()),
        Just("file:///etc/passwd".to_string()),
        Just("javascript:alert(1)".to_string()),
        Just("data:text/html,x".to_string()),
        Just("ftp://example.org/x".to_string()),
        Just("\\\\server\\share\\x".to_string()),
        Just("C:\\Windows\\x".to_string()),
        Just("httpx://example.org".to_string()),
        Just("https://example.org/\r\nX-Injected: 1".to_string()),
        Just("value\r\nX-Injected: 1".to_string()),
        Just("value\nX-Injected: 1".to_string()),
        Just("../../evil.exe".to_string()),
        Just("".to_string()),
        Just(" ".to_string()),
        "[ -~]{0,20}",
        any::<String>(),
    ]
}

fn header_name() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("Cookie".to_string()),
        Just("cookie ".to_string()),
        Just("COOKIE".to_string()),
        Just("Referer".to_string()),
        Just("User-Agent".to_string()),
        Just("Host".to_string()),
        Just(" Host".to_string()),
        Just("Content-Length".to_string()),
        Just("Transfer-Encoding".to_string()),
        Just("Connection".to_string()),
        Just("Range".to_string()),
        Just("Authorization".to_string()),
        Just("X-Custom".to_string()),
        Just("X Custom".to_string()),
        Just("X:Custom".to_string()),
        Just("X-Custom\r\nHost".to_string()),
        Just("Host\0".to_string()),
        Just("Hοst".to_string()),
        Just("".to_string()),
        "[A-Za-z-]{1,12}",
        any::<String>(),
    ]
}

type Parts = (String, Option<String>, Option<String>, Option<String>, Option<String>, Vec<(String, String)>);

fn build((url, filename, referrer, user_agent, cookies, headers): Parts) -> Download {
    Download { url, filename, referrer, user_agent, cookies, headers, captured: false, size: None, mime: None }
}

fn download_request() -> impl Strategy<Value = Parts> {
    (
        text(),
        proptest::option::of(text()),
        proptest::option::of(text()),
        proptest::option::of(text()),
        proptest::option::of(text()),
        proptest::collection::vec((header_name(), text()), 0..5),
    )
}

fn download_case(d: Download) -> Check {
    let asked = d.url.clone();
    let Some(u) = url_source(d) else {
        prop_assert!(!http_url(&asked));
        return Ok(());
    };
    let lower = u.url.to_ascii_lowercase();
    prop_assert!(lower.starts_with("http://") || lower.starts_with("https://"), "passed on {:?}", u.url);
    prop_assert_eq!(u.url.trim(), u.url.as_str());
    for (name, value) in &u.headers {
        prop_assert!(
            !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'),
            "header name {name:?}"
        );
        let n = name.to_ascii_lowercase();
        for banned in
            ["cookie", "referer", "user-agent", "host", "content-length", "transfer-encoding", "connection", "range"]
        {
            prop_assert!(n != banned, "the extension set {name}");
        }
        prop_assert!(!value.contains(['\r', '\n']), "line break in the value of {name}");
    }
    for v in [&u.cookies, &u.referer, &u.user_agent, &u.file_name].into_iter().flatten() {
        prop_assert!(!v.contains(['\r', '\n']) && !v.is_empty(), "{v:?}");
    }
    if let Some(r) = &u.referer {
        prop_assert!(http_url(r), "referer {r:?}");
    }
    // The extension has no way to supply a login.
    prop_assert!(u.username.is_none() && u.password.is_none());
    Ok(())
}

fn request_value() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::from),
        any::<i64>().prop_map(Value::from),
        any::<f64>().prop_map(|f| serde_json::Number::from_f64(f).map(Value::Number).unwrap_or(Value::Null)),
        text().prop_map(Value::from),
        Just(Value::from("ping")),
        Just(Value::from("config")),
        Just(Value::from("download")),
    ];
    let tree = leaf.prop_recursive(3, 24, 4, |inner| {
        prop_oneof![
            proptest::collection::vec(inner.clone(), 0..4).prop_map(Value::from),
            proptest::collection::vec(
                (
                    prop_oneof![
                        Just("type".to_string()),
                        Just("url".to_string()),
                        Just("filename".to_string()),
                        Just("headers".to_string()),
                        Just("cookies".to_string()),
                        Just("referrer".to_string()),
                        Just("userAgent".to_string()),
                        "[a-zA-Z]{0,6}"
                    ],
                    inner
                ),
                0..5
            )
            .prop_map(|kv| Value::Object(kv.into_iter().collect())),
        ]
    });
    // A well-formed download for an http link would start the app: such a
    // request is checked by `download_case` instead, and made harmless here.
    tree.prop_map(|mut v| {
        if v.get("type").and_then(Value::as_str) == Some("download")
            && v.get("url").and_then(Value::as_str).is_some_and(http_url)
        {
            v["url"] = Value::from("ftp://example.org/not-http");
        }
        v
    })
}

fn handle_case(rt: &tokio::runtime::Runtime, paths: &Paths, v: Value) -> Check {
    // Whatever was parsed as a download request goes through the same check.
    if let Ok(d) = serde_json::from_value::<Download>(v.clone()) {
        download_case(d)?;
    }
    let answer = rt.block_on(handle(paths, v, Instant::now()));
    let kind = answer.get("type").and_then(Value::as_str);
    prop_assert!(matches!(kind, Some("pong" | "config" | "error")), "unexpected answer {answer}");
    // The answer fits the browser's limit for messages from a host (1 MiB).
    prop_assert!(answer.to_string().len() < 1 << 20);
    Ok(())
}

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(400))]

    #[test]
    fn frames_never_panic_or_read_past_their_length(bytes in frames()) {
        frame_case(&bytes)?;
    }

    #[test]
    fn download_requests_pass_on_only_what_is_safe(d in download_request()) {
        download_case(build(d))?;
    }

    #[test]
    fn any_request_gets_an_answer(v in request_value()) {
        let dir = tempfile::tempdir().unwrap();
        handle_case(&rt(), &Paths::under(dir.path().to_path_buf()), v)?;
    }

    #[test]
    fn caller_check_takes_only_listed_extensions(args in proptest::collection::vec(prop_oneof![
        Just("chrome-extension://".to_string()),
        Just("chrome-extension:///".to_string()),
        Just("--parent-window=0".to_string()),
        Just("".to_string()),
        "chrome-extension://[a-p]{32}/",
        "[a-p]{32}",
        any::<String>(),
    ], 0..5)) {
        let ids = ext::ids();
        let listed = |a: &String| ids.chromium_origins().contains(a) || ids.firefox.contains(a);
        prop_assert_eq!(ids.caller_allowed(&args), args.iter().any(listed));
    }
}

#[test]
fn frame_limits() {
    let read = |bytes: &[u8]| {
        let mut input = Counting { data: bytes, taken: 0 };
        (read_frame(&mut input), input.taken)
    };
    assert_eq!(read(&frame(b"{\"type\":\"ping\"}")).0, Some(json!({ "type": "ping" })));
    // Nothing, a short length, an empty frame, a truncated body.
    assert_eq!(read(b""), (None, 0));
    assert_eq!(read(b"\x01\x00"), (None, 2));
    assert_eq!(read(&0u32.to_ne_bytes()), (None, 4));
    assert_eq!(read(&[&8u32.to_ne_bytes()[..], b"{}"].concat()).0, None);
    // The largest length there is: refused before a single byte of it is read or stored.
    let mut huge = u32::MAX.to_ne_bytes().to_vec();
    huge.extend_from_slice(&[b' '; 64]);
    assert_eq!(read(&huge), (None, 4));
    let mut over = ((MAX_REQUEST + 1) as u32).to_ne_bytes().to_vec();
    over.extend_from_slice(b"{}");
    assert_eq!(read(&over), (None, 4));
    // Exactly the limit is still a request.
    let mut body = b"\"".to_vec();
    body.resize(MAX_REQUEST - 1, b'a');
    body.push(b'"');
    assert!(read(&frame(&body)).0.is_some());
    // Not JSON, and JSON nested deeper than the parser goes.
    assert_eq!(read(&frame(b"\xff\xfe")).0, None);
    assert_eq!(read(&frame("[".repeat(100_000).as_bytes())).0, None);
}

#[test]
fn requests_that_are_not_downloads_of_web_links() {
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::under(dir.path().to_path_buf());
    for (req, want) in [
        (json!({ "type": "ping" }), "pong"),
        (json!({ "type": "config" }), "config"),
        (json!({ "type": "download", "url": "file:///etc/passwd" }), "error"),
        (json!({ "type": "download", "url": "javascript:alert(1)" }), "error"),
        (json!({ "type": "download" }), "error"),
        (json!({ "type": "download", "url": 5 }), "error"),
        (json!({ "type": "download", "url": "ftp://x/y", "headers": "no" }), "error"),
        (json!({ "type": "shutdown" }), "error"),
        (json!({ "type": 1 }), "error"),
        (json!([]), "error"),
        (json!(null), "error"),
    ] {
        let answer = rt.block_on(handle(&paths, req.clone(), Instant::now()));
        assert_eq!(answer["type"], want, "{req}");
    }
}

/// Long run: `cargo test -p ls-cli --bin lsync-native-host fuzz -- --ignored`
#[test]
#[ignore = "long run: 50,000 cases per property"]
fn long_run_50k() {
    let run = |f: &dyn Fn(&mut TestRunner)| {
        f(&mut TestRunner::new(Config { cases: 50_000, failure_persistence: None, ..Config::default() }))
    };
    run(&|r| r.run(&frames(), |b| frame_case(&b)).unwrap());
    run(&|r| r.run(&download_request(), |d| download_case(build(d))).unwrap());
    let rt = rt();
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::under(dir.path().to_path_buf());
    run(&|r| r.run(&request_value(), |v| handle_case(&rt, &paths, v)).unwrap());
}
