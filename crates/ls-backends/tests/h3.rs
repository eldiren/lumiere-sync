//! XFER-11: the HTTP/3 trial, against an HTTPS server and an HTTP/3 server on 127.0.0.1.
#![cfg(feature = "http3")]

use bytes::Bytes;
use futures::StreamExt;
use ls_backends::h3::Memory;
use ls_backends::{HttpBackend, HttpOptions};
use ls_testkit::{MemBackend, payload, vp};
use ls_vfs::*;
use ls_xfer::*;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// How the HTTP/3 server misbehaves.
#[derive(Clone, Copy, PartialEq)]
enum Fault {
    None,
    /// Answers 206 for a range that was not asked for.
    WrongRange,
    /// Answers 206 without `Content-Range`.
    NoContentRange,
    /// Sends 100 kB, then closes the connection.
    Cut,
}

struct Srv {
    data: Bytes,
    etag: Mutex<String>,
    alt_svc: Mutex<Option<String>>,
    tcp_bps: AtomicU64,
    h3_bps: AtomicU64,
    tcp_requests: AtomicU32,
    h3_requests: AtomicU32,
    h3_connections: AtomicU32,
    h3_fault: Mutex<Fault>,
    h3_seen: Mutex<Vec<HashMap<String, String>>>,
}

struct Answer {
    status: u16,
    headers: Vec<(&'static str, String)>,
    body: Bytes,
    /// First byte of the range, if this is a 206.
    start: Option<u64>,
}

impl Srv {
    fn answer(&self, h: &HashMap<String, String>) -> Answer {
        let etag = self.etag.lock().unwrap().clone();
        let len = self.data.len() as u64;
        let mut headers = vec![("etag", etag.clone()), ("accept-ranges", "bytes".to_string())];
        let if_range_ok = h.get("if-range").is_none_or(|v| *v == etag);
        let range = h.get("range").and_then(|v| {
            let (a, b) = v.strip_prefix("bytes=")?.split_once('-')?;
            let a: u64 = a.parse().ok()?;
            let b: u64 = if b.is_empty() { len - 1 } else { b.parse().ok()? };
            (a < len).then_some((a, b.min(len - 1)))
        });
        match range.filter(|_| if_range_ok) {
            Some((a, b)) => {
                headers.push(("content-range", format!("bytes {a}-{b}/{len}")));
                Answer { status: 206, headers, body: self.data.slice(a as usize..=b as usize), start: Some(a) }
            }
            None => Answer { status: 200, headers, body: self.data.clone(), start: None },
        }
    }
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

fn tls_config(alpn: &[u8]) -> rustls::ServerConfig {
    let key = rcgen::generate_simple_self_signed(vec!["localhost".to_string(), "127.0.0.1".to_string()]).unwrap();
    let cert = key.cert.der().clone();
    let key = rustls::pki_types::PrivateKeyDer::try_from(key.signing_key.serialize_der()).unwrap();
    let mut c = rustls::ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .unwrap();
    c.alpn_protocols = vec![alpn.to_vec()];
    c
}

/// A small HTTPS/1.1 server with keep-alive, throttled per connection.
async fn serve_tcp(srv: Arc<Srv>) -> u16 {
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls_config(b"http/1.1")));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((sock, _)) = l.accept().await else { return };
            let (srv, acceptor) = (srv.clone(), acceptor.clone());
            tokio::spawn(async move {
                let Ok(mut s) = acceptor.accept(sock).await else { return };
                let mut buf = Vec::new();
                loop {
                    let head_end = loop {
                        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break i;
                        }
                        let mut tmp = [0u8; 4096];
                        match s.read(&mut tmp).await {
                            Ok(n) if n > 0 => buf.extend_from_slice(&tmp[..n]),
                            _ => return,
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
                    buf.drain(..head_end + 4);
                    let h: HashMap<String, String> = head
                        .lines()
                        .skip(1)
                        .filter_map(|l| l.split_once(':'))
                        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
                        .collect();
                    srv.tcp_requests.fetch_add(1, Ordering::Relaxed);
                    let a = srv.answer(&h);
                    let mut out = format!("HTTP/1.1 {} X\r\ncontent-length: {}\r\n", a.status, a.body.len());
                    for (k, v) in &a.headers {
                        out.push_str(&format!("{k}: {v}\r\n"));
                    }
                    if let Some(alt) = &*srv.alt_svc.lock().unwrap() {
                        out.push_str(&format!("alt-svc: {alt}\r\n"));
                    }
                    out.push_str("\r\n");
                    if s.write_all(out.as_bytes()).await.is_err() {
                        return;
                    }
                    let bps = srv.tcp_bps.load(Ordering::Relaxed);
                    let mut ok = true;
                    let mut off = 0;
                    while ok && off < a.body.len() {
                        let n = 16384.min(a.body.len() - off);
                        if bps > 0 {
                            tokio::time::sleep(Duration::from_secs_f64(n as f64 / bps as f64)).await;
                        }
                        ok = s.write_all(&a.body[off..off + n]).await.is_ok() && s.flush().await.is_ok();
                        off += n;
                    }
                    if !ok {
                        return;
                    }
                }
            });
        }
    });
    port
}

/// An HTTP/3 server for the same file, on a UDP port of 127.0.0.1.
async fn serve_h3(srv: Arc<Srv>) -> u16 {
    let quic = quinn::crypto::rustls::QuicServerConfig::try_from(tls_config(b"h3")).unwrap();
    let endpoint =
        quinn::Endpoint::server(quinn::ServerConfig::with_crypto(Arc::new(quic)), "127.0.0.1:0".parse().unwrap())
            .unwrap();
    let port = endpoint.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Some(incoming) = endpoint.accept().await {
            let srv = srv.clone();
            tokio::spawn(async move {
                let Ok(conn) = incoming.await else { return };
                srv.h3_connections.fetch_add(1, Ordering::Relaxed);
                let Ok(mut h3c) =
                    h3::server::Connection::<_, Bytes>::new(h3_quinn::Connection::new(conn.clone())).await
                else {
                    return;
                };
                while let Ok(Some(resolver)) = h3c.accept().await {
                    let (srv, conn) = (srv.clone(), conn.clone());
                    tokio::spawn(async move {
                        let Ok((req, mut stream)) = resolver.resolve_request().await else { return };
                        let h: HashMap<String, String> = req
                            .headers()
                            .iter()
                            .map(|(k, v)| (k.as_str().to_string(), v.to_str().unwrap_or("").to_string()))
                            .collect();
                        srv.h3_requests.fetch_add(1, Ordering::Relaxed);
                        srv.h3_seen.lock().unwrap().push(h.clone());
                        let mut a = srv.answer(&h);
                        let fault = *srv.h3_fault.lock().unwrap();
                        if a.status == 206 {
                            match fault {
                                Fault::WrongRange => {
                                    let (n, len) = (a.body.len(), srv.data.len());
                                    a.headers.retain(|(k, _)| *k != "content-range");
                                    a.headers.push(("content-range", format!("bytes 0-{}/{len}", n - 1)));
                                    a.body = srv.data.slice(..n);
                                }
                                Fault::NoContentRange => a.headers.retain(|(k, _)| *k != "content-range"),
                                _ => {}
                            }
                        }
                        let mut resp = http::Response::builder().status(a.status);
                        for (k, v) in &a.headers {
                            resp = resp.header(*k, v);
                        }
                        resp = resp.header("content-length", a.body.len());
                        if stream.send_response(resp.body(()).unwrap()).await.is_err() {
                            return;
                        }
                        let body = if fault == Fault::Cut && a.start.is_some() {
                            a.body.slice(..a.body.len().min(100_000))
                        } else {
                            a.body.clone()
                        };
                        let bps = srv.h3_bps.load(Ordering::Relaxed);
                        let mut off = 0;
                        while off < body.len() {
                            let n = 4096.min(body.len() - off);
                            if bps > 0 {
                                tokio::time::sleep(Duration::from_secs_f64(n as f64 / bps as f64)).await;
                            }
                            if stream.send_data(body.slice(off..off + n)).await.is_err() {
                                return;
                            }
                            off += n;
                        }
                        if fault == Fault::Cut && a.start.is_some() {
                            tokio::time::sleep(Duration::from_millis(100)).await;
                            conn.close(0u32.into(), b"cut");
                            return;
                        }
                        let _ = stream.finish().await;
                    });
                }
            });
        }
    });
    port
}

struct Rig {
    srv: Arc<Srv>,
    url: String,
    /// Key of this origin in the HTTP/3 memory.
    key: String,
}

impl Rig {
    fn h3_requests(&self) -> u32 {
        self.srv.h3_requests.load(Ordering::Relaxed)
    }
    fn verdict(&self, now: SystemTime) -> Option<bool> {
        Memory::global().lookup(&self.key, now, None)
    }
}

/// An HTTPS server; `h3_port` chooses what its `Alt-Svc` points at (`None`: a real HTTP/3 server).
async fn rig(data: Bytes, h3_port: Option<u16>) -> Rig {
    let srv = Arc::new(Srv {
        data,
        etag: Mutex::new("\"v1\"".into()),
        alt_svc: Mutex::new(None),
        tcp_bps: AtomicU64::new(0),
        h3_bps: AtomicU64::new(0),
        tcp_requests: AtomicU32::new(0),
        h3_requests: AtomicU32::new(0),
        h3_connections: AtomicU32::new(0),
        h3_fault: Mutex::new(Fault::None),
        h3_seen: Mutex::new(vec![]),
    });
    let h3_port = match h3_port {
        Some(p) => p,
        None => serve_h3(srv.clone()).await,
    };
    *srv.alt_svc.lock().unwrap() = Some(format!("h2=\":1\"; ma=60, h3=\":{h3_port}\"; ma=3600"));
    let tcp_port = serve_tcp(srv.clone()).await;
    Rig { srv, url: format!("https://127.0.0.1:{tcp_port}/file.bin"), key: format!("127.0.0.1:{tcp_port}") }
}

fn http_opts() -> HttpOptions {
    HttpOptions { accept_invalid_certs: true, ..Default::default() }
}

fn xfer_opts(max_connections: usize) -> TransferOptions {
    TransferOptions {
        segment_threshold: 64 * 1024,
        min_split: 256 * 1024,
        initial_connections: 4,
        max_connections,
        retry_base_delay: Duration::from_millis(5),
        ..Default::default()
    }
}

async fn download(url: &str, o: HttpOptions) -> Bytes {
    download_with(url, o, 4).await
}

async fn download_with(url: &str, o: HttpOptions, max_connections: usize) -> Bytes {
    let src = HttpBackend::new(url, o).unwrap();
    let dst = MemBackend::posix("disk");
    let spec = TransferSpec {
        src: Arc::new(src),
        src_path: VPath::root(),
        dst: dst.arc(),
        dst_path: vp("out.bin"),
        src_entry: None,
    };
    let out = transfer_file(&spec, &xfer_opts(max_connections), Arc::new(NoSink)).await.unwrap();
    assert_eq!(out.strategy, Strategy::Segmented);
    dst.get("out.bin").unwrap()
}

async fn read_all(mut s: ByteStream) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    while let Some(c) = s.next().await {
        out.extend_from_slice(&c?);
    }
    Ok(out)
}

fn pin() -> VersionPin {
    VersionPin { etag: Some("\"v1\"".into()), ..Default::default() }
}

#[tokio::test]
async fn faster_h3_is_kept_for_later_segments_and_remembered() {
    let data = payload(6_000_000, 31);
    let r = rig(data.clone(), None).await;
    r.srv.tcp_bps.store(200_000, Ordering::Relaxed);
    r.srv.h3_bps.store(1_000_000, Ordering::Relaxed);
    let o = HttpOptions {
        cookies: Some("session=abc".into()),
        referer: Some("https://ref.example/page".into()),
        user_agent: Some("TestAgent/1".into()),
        headers: vec![("X-Extra".into(), "1".into())],
        ..http_opts()
    };
    assert_eq!(r.verdict(SystemTime::now()), None);
    // Room to add connections: the segments opened after the verdict are the "later" ones.
    assert_eq!(download_with(&r.url, o.clone(), 8).await, data);
    assert_eq!(r.verdict(SystemTime::now()), Some(true), "HTTP/3 was faster and is remembered");
    let first = r.h3_requests();
    assert!(first >= 2, "the trial segment and later segments went over HTTP/3, saw {first}");
    for h in r.srv.h3_seen.lock().unwrap().iter() {
        // The same request as over TCP (XFER-2, XFER-3).
        assert!(h["range"].starts_with("bytes="), "{h:?}");
        assert_eq!(h["if-range"], "\"v1\"");
        assert_eq!(h["accept-encoding"], "identity");
        assert_eq!(h["cookie"], "session=abc");
        assert_eq!(h["referer"], "https://ref.example/page");
        assert_eq!(h["user-agent"], "TestAgent/1");
        assert_eq!(h["x-extra"], "1");
    }

    // The next download of this host uses HTTP/3 without another trial:
    // every segment but the probe's goes over it.
    let tcp_before = r.srv.tcp_requests.load(Ordering::Relaxed);
    assert_eq!(download(&r.url, o).await, data);
    assert!(r.h3_requests() >= first + 3, "{} then {}", first, r.h3_requests());
    assert_eq!(r.srv.tcp_requests.load(Ordering::Relaxed), tcp_before + 1, "only the probe used TCP");
    assert!(r.srv.h3_connections.load(Ordering::Relaxed) >= 4, "parallel segments have their own connections");
}

#[tokio::test]
async fn slower_h3_is_dropped_and_not_tried_again_for_a_day() {
    let data = payload(4_000_000, 32);
    let r = rig(data.clone(), None).await;
    r.srv.tcp_bps.store(500_000, Ordering::Relaxed);
    r.srv.h3_bps.store(60_000, Ordering::Relaxed);
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("h3.json");
    let ahead = Arc::new(AtomicU64::new(0));
    let clock = {
        let ahead = ahead.clone();
        let base = SystemTime::now();
        move || base + Duration::from_secs(ahead.load(Ordering::Relaxed))
    };
    let o = HttpOptions { h3_cache_file: Some(cache.clone()), h3_clock: Some(Arc::new(clock.clone())), ..http_opts() };

    assert_eq!(download(&r.url, o.clone()).await, data);
    assert_eq!(r.h3_requests(), 1, "one segment was the trial");
    assert_eq!(r.verdict(clock()), Some(false));
    let saved = std::fs::read_to_string(&cache).unwrap();
    let saved: serde_json::Value = serde_json::from_str(&saved).unwrap();
    assert_eq!(saved[&r.key]["use_h3"], false, "{saved}");

    // Within 24 hours: no second trial.
    ahead.store(23 * 3600, Ordering::Relaxed);
    assert_eq!(download(&r.url, o.clone()).await, data);
    assert_eq!(r.h3_requests(), 1);

    // After 24 hours the verdict has expired and HTTP/3 is tried again.
    ahead.store(25 * 3600, Ordering::Relaxed);
    assert_eq!(r.verdict(clock()), None);
    assert_eq!(download(&r.url, o).await, data);
    assert_eq!(r.h3_requests(), 2);
    assert_eq!(r.verdict(clock()), Some(false));
}

#[tokio::test]
async fn blocked_udp_falls_back_to_tcp() {
    // A UDP port that swallows everything, like a firewall that drops QUIC.
    let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let data = payload(2_000_000, 33);
    let r = rig(data.clone(), Some(silent.local_addr().unwrap().port())).await;
    r.srv.tcp_bps.store(1_000_000, Ordering::Relaxed);
    let t0 = Instant::now();
    assert_eq!(download(&r.url, http_opts()).await, data);
    assert!(t0.elapsed() < Duration::from_secs(8), "took {:?}", t0.elapsed());
    assert_eq!(r.verdict(SystemTime::now()), Some(false));

    // Remembered: the next download does not wait for a handshake at all.
    r.srv.tcp_bps.store(0, Ordering::Relaxed);
    let t0 = Instant::now();
    assert_eq!(download(&r.url, http_opts()).await, data);
    assert!(t0.elapsed() < Duration::from_millis(1500), "took {:?}", t0.elapsed());

    // A closed port behaves the same.
    let closed = {
        let s = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        s.local_addr().unwrap().port()
    };
    let r = rig(data.clone(), Some(closed)).await;
    r.srv.tcp_bps.store(1_000_000, Ordering::Relaxed);
    assert_eq!(download(&r.url, http_opts()).await, data);
    assert_eq!(r.verdict(SystemTime::now()), Some(false));
}

#[tokio::test]
async fn udp_blocked_after_h3_was_chosen_falls_back_at_once() {
    let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let data = payload(1_000_000, 34);
    let r = rig(data.clone(), Some(silent.local_addr().unwrap().port())).await;
    Memory::global().record(&r.key, true, SystemTime::now(), None);
    let b = HttpBackend::new(&r.url, http_opts()).unwrap();
    b.stat(&VPath::root()).await.unwrap();
    // No error reaches the caller: the range arrives over TCP.
    let got = read_all(b.read_range(&VPath::root(), 300_000..700_000, &pin()).await.unwrap()).await.unwrap();
    assert_eq!(got, &data[300_000..700_000]);
    assert_eq!(r.verdict(SystemTime::now()), Some(false));
}

#[tokio::test]
async fn wrong_or_missing_content_range_in_the_trial_falls_back() {
    for fault in [Fault::WrongRange, Fault::NoContentRange] {
        let data = payload(3_000_000, 35);
        let r = rig(data.clone(), None).await;
        *r.srv.h3_fault.lock().unwrap() = fault;
        r.srv.tcp_bps.store(1_000_000, Ordering::Relaxed);
        assert_eq!(download(&r.url, http_opts()).await, data);
        assert_eq!(r.h3_requests(), 1);
        assert_eq!(r.verdict(SystemTime::now()), Some(false));
    }
}

#[tokio::test]
async fn h3_dying_during_the_trial_continues_over_tcp() {
    let data = payload(3_000_000, 36);
    let r = rig(data.clone(), None).await;
    *r.srv.h3_fault.lock().unwrap() = Fault::Cut;
    r.srv.tcp_bps.store(1_000_000, Ordering::Relaxed);
    r.srv.h3_bps.store(400_000, Ordering::Relaxed);
    assert_eq!(download(&r.url, http_opts()).await, data);
    assert_eq!(r.h3_requests(), 1);
    assert_eq!(r.verdict(SystemTime::now()), Some(false));
}

#[tokio::test]
async fn chosen_h3_keeps_the_version_pin() {
    let data = payload(1_000_000, 37);
    let r = rig(data.clone(), None).await;
    Memory::global().record(&r.key, true, SystemTime::now(), None);
    let b = HttpBackend::new(&r.url, http_opts()).unwrap();
    b.stat(&VPath::root()).await.unwrap();
    let root = VPath::root();

    let got = read_all(b.read_range(&root, 200_000..500_000, &pin()).await.unwrap()).await.unwrap();
    assert_eq!(got, &data[200_000..500_000]);
    assert_eq!(r.h3_requests(), 1);
    // A second range reuses the idle connection.
    let got = read_all(b.read_range(&root, 500_000..1_000_000, &pin()).await.unwrap()).await.unwrap();
    assert_eq!(got, &data[500_000..]);
    assert_eq!((r.h3_requests(), r.srv.h3_connections.load(Ordering::Relaxed)), (2, 1));
    // The first range of the file is the probe response, over TCP.
    let got = read_all(b.read_range(&root, 0..200_000, &pin()).await.unwrap()).await.unwrap();
    assert_eq!(got, &data[..200_000]);
    assert_eq!(r.h3_requests(), 2);

    // XFER-2 over HTTP/3: a wrong range and a changed file are reported as over TCP.
    *r.srv.h3_fault.lock().unwrap() = Fault::WrongRange;
    let e = b.read_range(&root, 200_000..500_000, &pin()).await.err().unwrap();
    assert_eq!(e.kind, ErrorKind::RangeNotSupported);
    *r.srv.h3_fault.lock().unwrap() = Fault::None;
    *r.srv.etag.lock().unwrap() = "\"v2\"".into();
    let e = b.read_range(&root, 200_000..500_000, &pin()).await.err().unwrap();
    assert_eq!(e.kind, ErrorKind::Changed);
    assert_eq!(r.h3_requests(), 4);
    assert_eq!(r.verdict(SystemTime::now()), Some(true), "these errors are not a reason to drop HTTP/3");
}

#[tokio::test]
async fn no_trial_without_alt_svc_or_for_a_single_stream() {
    // Not advertised: HTTP/3 is never contacted.
    let data = payload(2_000_000, 38);
    let r = rig(data.clone(), None).await;
    *r.srv.alt_svc.lock().unwrap() = Some("h2=\":443\", h3=\"other.example:443\"".into());
    r.srv.tcp_bps.store(2_000_000, Ordering::Relaxed);
    assert_eq!(download(&r.url, http_opts()).await, data);
    assert_eq!((r.h3_requests(), r.verdict(SystemTime::now())), (0, None));

    // Advertised, but a lone resumed stream has nothing to compare with.
    let r = rig(data.clone(), None).await;
    let b = HttpBackend::new(&r.url, http_opts()).unwrap();
    b.stat(&VPath::root()).await.unwrap();
    let got = read_all(b.read_range(&VPath::root(), 500_000..2_000_000, &pin()).await.unwrap()).await.unwrap();
    assert_eq!(got, &data[500_000..]);
    assert_eq!((r.h3_requests(), r.verdict(SystemTime::now())), (0, None));
}
