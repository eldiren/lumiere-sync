//! HTTP backend against a local server that misbehaves on request (§12.2 fault injection).

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Response, StatusCode, header};
use axum::routing::get;
use bytes::Bytes;
use ls_backends::{HttpBackend, HttpOptions};
use ls_testkit::{MemBackend, payload, vp};
use ls_vfs::*;
use ls_xfer::*;
use md5::Digest;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

struct Srv {
    data: Mutex<Bytes>,
    etag: Mutex<String>,
    requests: AtomicU32,
    range_requests: AtomicU32,
    flaky_left: AtomicU32,
    busy_left: AtomicU32,
    expired: AtomicBool,
    per_conn_bps: AtomicU64,
    seen_cookie: Mutex<Option<String>>,
    seen_if_range: Mutex<Vec<String>>,
}

type S = Arc<Srv>;

fn parse_range(h: &HeaderMap, len: u64) -> Option<(u64, u64)> {
    let v = h.get(header::RANGE)?.to_str().ok()?.strip_prefix("bytes=")?;
    let (a, b) = v.split_once('-')?;
    let s: u64 = a.parse().ok()?;
    let e: u64 = if b.is_empty() { len.saturating_sub(1) } else { b.parse().ok()? };
    (s < len).then_some((s, e.min(len.saturating_sub(1))))
}

fn throttled(data: Bytes, bps: u64, cut_after: Option<usize>) -> Body {
    let s = async_stream(data, bps, cut_after);
    Body::from_stream(s)
}

fn async_stream(
    data: Bytes,
    bps: u64,
    cut_after: Option<usize>,
) -> impl futures::Stream<Item = std::io::Result<Bytes>> {
    futures::stream::unfold((0usize, data), move |(off, data)| async move {
        if off >= data.len() {
            return None;
        }
        if let Some(c) = cut_after
            && off >= c
        {
            // Let the bytes sent so far reach the client before the drop.
            tokio::time::sleep(Duration::from_millis(30)).await;
            return Some((Err(std::io::Error::other("cut")), (data.len(), data)));
        }
        let n = 16384.min(data.len() - off);
        if bps > 0 {
            tokio::time::sleep(Duration::from_secs_f64(n as f64 / bps as f64)).await;
        }
        Some((Ok(data.slice(off..off + n)), (off + n, data)))
    })
}

fn md5hex(s: &str) -> String {
    hex::encode(md5::Md5::digest(s.as_bytes()))
}

async fn serve(State(s): State<S>, Path(kind): Path<String>, h: HeaderMap) -> Response<Body> {
    s.requests.fetch_add(1, Ordering::Relaxed);
    let data = s.data.lock().unwrap().clone();
    let etag = s.etag.lock().unwrap().clone();
    let len = data.len() as u64;
    let bps = s.per_conn_bps.load(Ordering::Relaxed);
    if let Some(c) = h.get(header::COOKIE).and_then(|v| v.to_str().ok()) {
        *s.seen_cookie.lock().unwrap() = Some(c.to_string());
    }
    if let Some(c) = h.get(header::IF_RANGE).and_then(|v| v.to_str().ok()) {
        s.seen_if_range.lock().unwrap().push(c.to_string());
    }
    let mut rb = Response::builder();
    match kind.as_str() {
        "redirect" => {
            return rb.status(StatusCode::FOUND).header(header::LOCATION, "/file").body(Body::empty()).unwrap();
        }
        "norange" => {
            return rb.header(header::CONTENT_LENGTH, len).body(throttled(data, bps, None)).unwrap();
        }
        "chunked" => {
            return rb.body(throttled(data, bps, None)).unwrap();
        }
        "gzip" => {
            // Claims an encoding even though we asked for identity.
            return rb
                .header(header::CONTENT_ENCODING, "gzip")
                .header(header::CONTENT_LENGTH, len)
                .body(Body::from(data))
                .unwrap();
        }
        "expiring" if s.expired.load(Ordering::Relaxed) => {
            return rb.status(StatusCode::FORBIDDEN).body(Body::empty()).unwrap();
        }
        "busy" if s.busy_left.load(Ordering::Relaxed) > 0 => {
            s.busy_left.fetch_sub(1, Ordering::Relaxed);
            return rb
                .status(StatusCode::SERVICE_UNAVAILABLE)
                .header(header::RETRY_AFTER, "0")
                .body(Body::empty())
                .unwrap();
        }
        "basic" => {
            if h.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) != Some("Basic dXNlcjpwYXNz") {
                return rb
                    .status(StatusCode::UNAUTHORIZED)
                    .header(header::WWW_AUTHENTICATE, "Basic realm=\"t\"")
                    .body(Body::empty())
                    .unwrap();
            }
        }
        "digest" => {
            let ok = h.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).is_some_and(|a| {
                let field = |k: &str| {
                    a.split(',').map(str::trim).find_map(|p| {
                        let p = p.strip_prefix("Digest ").unwrap_or(p);
                        p.strip_prefix(&format!("{k}=")).map(|v| v.trim_matches('"').to_string())
                    })
                };
                let (Some(nc), Some(cnonce), Some(resp), Some(uri)) =
                    (field("nc"), field("cnonce"), field("response"), field("uri"))
                else {
                    return false;
                };
                let ha1 = md5hex("user:realm:pass");
                let ha2 = md5hex(&format!("GET:{uri}"));
                resp == md5hex(&format!("{ha1}:abc123:{nc}:{cnonce}:auth:{ha2}"))
            });
            if !ok {
                return rb
                    .status(StatusCode::UNAUTHORIZED)
                    .header(
                        header::WWW_AUTHENTICATE,
                        "Digest realm=\"realm\", nonce=\"abc123\", qop=\"auth\", algorithm=MD5",
                    )
                    .body(Body::empty())
                    .unwrap();
            }
        }
        "disposition" => {
            rb = rb.header(header::CONTENT_DISPOSITION, "attachment; filename=\"../../evil name.bin\"");
        }
        _ => {}
    }
    rb = rb
        .header(header::ETAG, &etag)
        .header(header::LAST_MODIFIED, "Wed, 21 Oct 2015 07:28:00 GMT")
        .header(header::ACCEPT_RANGES, "bytes");
    let cut = if kind == "flaky" && s.flaky_left.load(Ordering::Relaxed) > 0 {
        s.flaky_left.fetch_sub(1, Ordering::Relaxed);
        Some(40_000)
    } else {
        None
    };
    // §12.2 "wrong ranges": asked for bytes a-b, the server sends the first b-a+1 bytes of the file and says so.
    if kind == "wrongrange"
        && let Some((a, b)) = parse_range(&h, len)
        && a > 0
    {
        s.range_requests.fetch_add(1, Ordering::Relaxed);
        let n = b - a;
        return rb
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::CONTENT_RANGE, format!("bytes 0-{n}/{len}"))
            .header(header::CONTENT_LENGTH, n + 1)
            .body(Body::from(data.slice(0..=n as usize)))
            .unwrap();
    }
    // §12.2 "200 in place of 206": the first range request is honoured, every later one gets the whole file.
    if kind == "ignorerange" && parse_range(&h, len).is_some_and(|(a, _)| a > 0) {
        return rb.header(header::CONTENT_LENGTH, len).body(throttled(data, bps, None)).unwrap();
    }
    let if_range_ok = h
        .get(header::IF_RANGE)
        .and_then(|v| v.to_str().ok())
        .is_none_or(|v| v == etag || v == "Wed, 21 Oct 2015 07:28:00 GMT");
    match parse_range(&h, len).filter(|_| if_range_ok) {
        Some((a, b)) => {
            s.range_requests.fetch_add(1, Ordering::Relaxed);
            let body = data.slice(a as usize..=b as usize);
            rb.status(StatusCode::PARTIAL_CONTENT)
                .header(header::CONTENT_RANGE, format!("bytes {a}-{b}/{len}"))
                .header(header::CONTENT_LENGTH, b - a + 1)
                .body(throttled(body, bps, cut))
                .unwrap()
        }
        None => rb.header(header::CONTENT_LENGTH, len).body(throttled(data, bps, cut)).unwrap(),
    }
}

async fn start(data: Bytes) -> (S, String) {
    let s: S = Arc::new(Srv {
        data: Mutex::new(data),
        etag: Mutex::new("\"v1\"".into()),
        requests: AtomicU32::new(0),
        range_requests: AtomicU32::new(0),
        flaky_left: AtomicU32::new(0),
        busy_left: AtomicU32::new(0),
        expired: AtomicBool::new(false),
        per_conn_bps: AtomicU64::new(0),
        seen_cookie: Mutex::new(None),
        seen_if_range: Mutex::new(vec![]),
    });
    let app = axum::Router::new().route("/{kind}", get(serve)).with_state(s.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (s, base)
}

fn opts() -> TransferOptions {
    TransferOptions {
        segment_threshold: 64 * 1024,
        min_split: 32 * 1024,
        retry_base_delay: Duration::from_millis(5),
        ..Default::default()
    }
}

async fn download(
    url: &str,
    o: HttpOptions,
    t: &TransferOptions,
) -> (Result<TransferOutcome>, MemBackend, HttpBackend) {
    let src = HttpBackend::new(url, o).unwrap();
    let dst = MemBackend::posix("disk");
    let spec = TransferSpec {
        src: Arc::new(src.clone()),
        src_path: VPath::root(),
        dst: dst.arc(),
        dst_path: vp("out.bin"),
        src_entry: None,
    };
    (transfer_file(&spec, t, Arc::new(NoSink)).await, dst, src)
}

#[tokio::test]
async fn ranged_download_is_segmented_and_reuses_probe() {
    let data = payload(2_000_000, 1);
    let (s, base) = start(data.clone()).await;
    let (out, dst, _) = download(&format!("{base}/file"), HttpOptions::default(), &opts()).await;
    let out = out.unwrap();
    assert_eq!(out.strategy, Strategy::Segmented);
    assert_eq!(dst.get("out.bin").unwrap(), data);
    assert!(out.connections_peak >= 4);
    // XFER-1: the probe response is the first segment, so requests == segments opened.
    assert!(s.range_requests.load(Ordering::Relaxed) >= 4);
    // XFER-2: later requests are pinned with If-Range.
    assert!(s.seen_if_range.lock().unwrap().iter().all(|v| v == "\"v1\""));
    assert!(!s.seen_if_range.lock().unwrap().is_empty());
}

#[tokio::test]
async fn server_without_ranges_falls_back_to_one_connection() {
    let data = payload(500_000, 2);
    let (s, base) = start(data.clone()).await;
    let (out, dst, _) = download(&format!("{base}/norange"), HttpOptions::default(), &opts()).await;
    let out = out.unwrap();
    assert_eq!(out.strategy, Strategy::SingleStream);
    assert!(out.why.contains("range"), "{}", out.why);
    assert_eq!(dst.get("out.bin").unwrap(), data);
    assert_eq!(s.requests.load(Ordering::Relaxed), 1, "the probe response must be reused, not refetched");
}

#[tokio::test]
async fn unknown_size_stream_downloads_fully() {
    let data = payload(300_000, 3);
    let (_s, base) = start(data.clone()).await;
    let (out, dst, _) = download(&format!("{base}/chunked"), HttpOptions::default(), &opts()).await;
    let out = out.unwrap();
    assert_eq!(out.strategy, Strategy::SingleStream);
    assert_eq!(out.entry.size, 300_000);
    assert_eq!(dst.get("out.bin").unwrap(), data);
}

#[tokio::test]
async fn encoded_response_is_never_segmented() {
    let data = payload(200_000, 4);
    let (_s, base) = start(data.clone()).await;
    let (out, _dst, _) = download(&format!("{base}/gzip"), HttpOptions::default(), &opts()).await;
    assert_eq!(out.unwrap().strategy, Strategy::SingleStream, "offsets are meaningless on encoded bodies (XFER-3)");
}

#[tokio::test]
async fn dropped_connections_resume_mid_file() {
    let data = payload(1_500_000, 5);
    let (s, base) = start(data.clone()).await;
    s.flaky_left.store(6, Ordering::Relaxed);
    let mut t = opts();
    t.max_retries = 10;
    let (out, dst, _) = download(&format!("{base}/flaky"), HttpOptions::default(), &t).await;
    out.unwrap();
    assert_eq!(dst.get("out.bin").unwrap(), data);
    assert_eq!(s.flaky_left.load(Ordering::Relaxed), 0, "every injected drop was hit and survived");
}

#[tokio::test]
async fn transient_failure_on_first_contact_is_retried() {
    let data = payload(50_000, 20);
    let (s, base) = start(data.clone()).await;
    s.busy_left.store(2, Ordering::Relaxed);
    let (out, dst, _) = download(&format!("{base}/busy"), HttpOptions::default(), &opts()).await;
    out.unwrap();
    assert_eq!(dst.get("out.bin").unwrap(), data);
}

#[tokio::test]
async fn redirects_are_followed_and_segmented() {
    let data = payload(800_000, 6);
    let (_s, base) = start(data.clone()).await;
    let (out, dst, src) = download(&format!("{base}/redirect"), HttpOptions::default(), &opts()).await;
    assert_eq!(out.unwrap().strategy, Strategy::Segmented);
    assert_eq!(dst.get("out.bin").unwrap(), data);
    assert_eq!(src.suggested_name(), "file");
}

#[tokio::test]
async fn basic_and_digest_auth() {
    let data = payload(300_000, 7);
    let (_s, base) = start(data.clone()).await;
    for kind in ["basic", "digest"] {
        let o = HttpOptions { username: Some("user".into()), password: Some("pass".into()), ..Default::default() };
        let (out, dst, _) = download(&format!("{base}/{kind}"), o, &opts()).await;
        out.unwrap_or_else(|e| panic!("{kind}: {e}"));
        assert_eq!(dst.get("out.bin").unwrap(), data, "{kind}");
        let (out, _, _) = download(&format!("{base}/{kind}"), HttpOptions::default(), &opts()).await;
        assert_eq!(out.unwrap_err().kind, ErrorKind::Auth, "{kind} without credentials");
    }
}

#[tokio::test]
async fn cookies_and_headers_are_sent() {
    let (s, base) = start(payload(1000, 8)).await;
    let o = HttpOptions { cookies: Some("session=abc".into()), ..Default::default() };
    download(&format!("{base}/file"), o, &opts()).await.0.unwrap();
    assert_eq!(s.seen_cookie.lock().unwrap().as_deref(), Some("session=abc"));
}

#[tokio::test]
async fn hostile_content_disposition_is_sanitised() {
    let (_s, base) = start(payload(1000, 9)).await;
    let b = HttpBackend::new(&format!("{base}/disposition"), HttpOptions::default()).unwrap();
    b.stat(&VPath::root()).await.unwrap();
    assert_eq!(b.suggested_name(), "evil name.bin");
}

#[tokio::test]
async fn throttling_responses_are_retried() {
    let data = payload(100_000, 10);
    let (s, base) = start(data.clone()).await;
    s.busy_left.store(1, Ordering::Relaxed);
    let b = HttpBackend::new(&format!("{base}/busy"), HttpOptions::default()).unwrap();
    let e = b.stat(&VPath::root()).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::Throttled);
    assert_eq!(e.retry_after, Some(0));
    b.stat(&VPath::root()).await.unwrap();
}

#[tokio::test]
async fn missing_file_and_bad_scheme() {
    let (_s, base) = start(payload(10, 11)).await;
    assert!(HttpBackend::new("ftp://x/y", HttpOptions::default()).is_err());
    let b = HttpBackend::new(&format!("{base}/a/b"), HttpOptions::default()).unwrap();
    assert_eq!(b.stat(&VPath::root()).await.unwrap_err().kind, ErrorKind::NotFound);
}

#[tokio::test]
async fn changed_file_mid_download_is_refused() {
    let data = payload(3_000_000, 12);
    let (s, base) = start(data).await;
    s.per_conn_bps.store(300_000, Ordering::Relaxed);
    let s2 = s.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(400)).await;
        *s2.data.lock().unwrap() = payload(3_000_000, 13);
        *s2.etag.lock().unwrap() = "\"v2\"".into();
    });
    let mut t = opts();
    t.initial_connections = 1;
    let (out, dst, _) = download(&format!("{base}/file"), HttpOptions::default(), &t).await;
    assert_eq!(out.unwrap_err().kind, ErrorKind::Changed);
    assert!(!dst.exists("out.bin"), "mixed versions must never be saved (XFER-2)");
}

#[tokio::test]
async fn expired_link_pauses_and_renewal_checks_identity() {
    let data = payload(3_000_000, 14);
    let (s, base) = start(data.clone()).await;
    s.per_conn_bps.store(400_000, Ordering::Relaxed);
    let src = HttpBackend::new(&format!("{base}/expiring"), HttpOptions::default()).unwrap();
    let dst = MemBackend::posix("disk");
    let spec = TransferSpec {
        src: Arc::new(src.clone()),
        src_path: VPath::root(),
        dst: dst.arc(),
        dst_path: vp("out.bin"),
        src_entry: None,
    };

    #[derive(Default)]
    struct Rec(Mutex<Option<ResumeState>>);
    impl ProgressSink for Rec {
        fn checkpoint(&self, st: &ResumeState) {
            *self.0.lock().unwrap() = Some(st.clone());
        }
    }
    let rec = Arc::new(Rec::default());
    let s2 = s.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(1500)).await;
        s2.expired.store(true, Ordering::Relaxed);
    });
    let mut t = opts();
    t.initial_connections = 1;
    t.max_connections = 4;
    let e = transfer_file(&spec, &t, rec.clone()).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::LinkExpired, "{e}");
    let state = rec.0.lock().unwrap().clone().expect("checkpoint kept for resume");

    // A refreshed link to a *different* file is refused…
    *s.etag.lock().unwrap() = "\"other\"".into();
    assert_eq!(src.renew(&format!("{base}/file")).await.unwrap_err().kind, ErrorKind::Changed);
    // …the same file is accepted and the download resumes (XFER-8).
    *s.etag.lock().unwrap() = "\"v1\"".into();
    s.per_conn_bps.store(0, Ordering::Relaxed);
    src.renew(&format!("{base}/file")).await.unwrap();
    let mut t2 = opts();
    t2.resume = Some(state);
    transfer_file(&spec, &t2, Arc::new(NoSink)).await.unwrap();
    assert_eq!(dst.get("out.bin").unwrap(), data);
}

#[tokio::test]
async fn acceleration_on_a_per_connection_limited_server() {
    // §12.1 row 1 in miniature: each connection is capped, more connections = more speed.
    let data = payload(4_000_000, 15);
    let (s, base) = start(data.clone()).await;
    s.per_conn_bps.store(1_000_000, Ordering::Relaxed);
    let mut one = opts();
    one.initial_connections = 1;
    one.max_connections = 1;
    let t0 = std::time::Instant::now();
    download(&format!("{base}/file"), HttpOptions::default(), &one).await.0.unwrap();
    let single = t0.elapsed().as_secs_f64();
    let mut many = opts();
    many.initial_connections = 8;
    many.max_connections = 8;
    let t0 = std::time::Instant::now();
    let (out, dst, _) = download(&format!("{base}/file"), HttpOptions::default(), &many).await;
    let multi = t0.elapsed().as_secs_f64();
    out.unwrap();
    assert_eq!(dst.get("out.bin").unwrap(), data);
    assert!(multi * 3.0 < single, "8 connections: {multi:.2}s, 1 connection: {single:.2}s");
}

/// §12.2 "wrong ranges". Bytes from the wrong place must never end up in the file:
/// the download fails with nothing saved, or it notices and fetches the file another way.
#[tokio::test]
async fn a_wrong_range_is_never_written_into_the_file() {
    let data = payload(1_500_000, 30);
    let (s, base) = start(data.clone()).await;
    let (out, dst, _) = download(&format!("{base}/wrongrange"), HttpOptions::default(), &opts()).await;
    assert!(s.range_requests.load(Ordering::Relaxed) >= 2, "the server was never asked for a later range");
    match out {
        Ok(_) => assert_eq!(dst.get("out.bin").unwrap(), data, "the saved file holds bytes from the wrong range"),
        Err(e) => {
            assert_eq!(e.kind, ErrorKind::RangeNotSupported, "{e}");
            assert!(e.message.contains("range"), "{e}");
            assert!(!dst.exists("out.bin"), "a file was saved although the download failed");
        }
    }
    assert!(dst.paths().iter().all(|p| p == "out.bin"), "left behind: {:?}", dst.paths());
}

/// §12.2 "`200` in place of `206`". A whole file sent where a part was asked
/// for must not be written at the part's offset.
#[tokio::test]
async fn a_full_body_in_place_of_a_range_is_never_spliced_in() {
    let data = payload(1_500_000, 31);
    let (s, base) = start(data.clone()).await;
    let (out, dst, _) = download(&format!("{base}/ignorerange"), HttpOptions::default(), &opts()).await;
    assert!(s.requests.load(Ordering::Relaxed) >= 2, "the server was never asked for a later range");
    match out {
        Ok(_) => assert_eq!(dst.get("out.bin").unwrap(), data, "the saved file is not the file on the server"),
        Err(e) => {
            // With a validator sent, a full body means "that version is gone".
            assert!(matches!(e.kind, ErrorKind::Changed | ErrorKind::RangeNotSupported), "{e}");
            assert!(!dst.exists("out.bin"), "a file was saved although the download failed");
        }
    }
    assert!(dst.paths().iter().all(|p| p == "out.bin"), "left behind: {:?}", dst.paths());
}

/// The same server, one connection: nothing but the first request is made, and the file arrives whole.
#[tokio::test]
async fn a_server_that_ignores_later_ranges_still_serves_one_connection() {
    let data = payload(400_000, 32);
    let (_s, base) = start(data.clone()).await;
    let mut t = opts();
    t.initial_connections = 1;
    t.max_connections = 1;
    let (out, dst, _) = download(&format!("{base}/ignorerange"), HttpOptions::default(), &t).await;
    out.unwrap();
    assert_eq!(dst.get("out.bin").unwrap(), data);
}
