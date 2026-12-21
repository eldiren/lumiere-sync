//! HTTP/3 trial for downloads (XFER-11).
//!
//! A server that advertises HTTP/3 in `Alt-Svc` gets one segment of a
//! segmented download over QUIC while the others stay on TCP. HTTP/3 is kept
//! only if that segment clearly outruns the TCP workers. The verdict is
//! remembered per host for 24 hours. Anything that goes wrong during the trial
//! (UDP blocked, handshake too slow, a wrong answer) sends the segment back to
//! TCP without an error.
//!
//! As with XFER-10, segments running at the same time each have their own
//! QUIC connection, and so their own congestion window. A connection is
//! reused only after its segment is done.

use bytes::{Buf, Bytes};
use futures::StreamExt;
use futures::stream::BoxStream;
use ls_vfs::ByteStream;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use url::Url;

/// Source of wall-clock time; tests replace it to move 24 hours ahead.
pub type Clock = Arc<dyn Fn() -> SystemTime + Send + Sync>;

/// How long a verdict stays valid.
pub const REMEMBER: Duration = Duration::from_secs(24 * 3600);
/// A QUIC handshake slower than this counts as "UDP is blocked".
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);
/// Time allowed from sending the request to receiving the response headers.
const HEADERS_TIMEOUT: Duration = Duration::from_secs(5);
/// A trial segment that delivers nothing for this long has failed.
pub(crate) const STALL_TIMEOUT: Duration = Duration::from_secs(3);
/// Length of the measurement.
const WINDOW: Duration = Duration::from_secs(1);
/// A segment that ends before the window is judged only if it carried this much.
const MIN_SAMPLE: u64 = 64 * 1024;
/// Shorter ranges are not worth a trial.
const MIN_TRIAL_LEN: u64 = 128 * 1024;
/// HTTP/3 must beat the mean TCP connection by this factor to be kept.
const GAIN: f64 = 1.15;
/// TCP connection-seconds needed inside the window for a comparison.
const MIN_REF_WINDOW: f64 = 0.5;
/// TCP connection-seconds needed overall when the window was too short.
const MIN_REF_TOTAL: f64 = 0.5;
const MAX_IDLE_CONNECTIONS: usize = 8;
const IDLE_REUSE: Duration = Duration::from_secs(10);

// ---------------------------------------------------------------- Alt-Svc

/// Split on `sep` outside double-quoted strings.
fn split_unquoted(s: &str, sep: char) -> Vec<&str> {
    let mut out = Vec::new();
    let (mut start, mut quoted, mut escaped) = (0, false, false);
    for (i, c) in s.char_indices() {
        if escaped {
            escaped = false;
        } else if quoted && c == '\\' {
            escaped = true;
        } else if c == '"' {
            quoted = !quoted;
        } else if c == sep && !quoted {
            out.push(&s[start..i]);
            start = i + c.len_utf8();
        }
    }
    out.push(&s[start..]);
    out
}

fn unquote(s: &str) -> Option<String> {
    let s = s.trim();
    let Some(inner) = s.strip_prefix('"') else {
        return (!s.contains('"')).then(|| s.to_string());
    };
    let inner = inner.strip_suffix('"')?;
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => out.push(chars.next()?),
            '"' => return None,
            c => out.push(c),
        }
    }
    Some(out)
}

/// The UDP port on which `origin_host` offers HTTP/3, from the `Alt-Svc`
/// header values of a response (RFC 7838). The first usable entry wins.
/// `clear`, entries for another host, other protocols and `ma=0` give nothing.
pub fn alt_svc_h3_port<'a>(values: impl IntoIterator<Item = &'a str>, origin_host: &str) -> Option<u16> {
    let mut found = None;
    for value in values {
        if value.trim().eq_ignore_ascii_case("clear") {
            return None;
        }
        for entry in split_unquoted(value, ',') {
            let mut parts = split_unquoted(entry, ';').into_iter();
            let Some((proto, authority)) = parts.next().and_then(|p| p.split_once('=')) else { continue };
            if proto.trim() != "h3" {
                continue;
            }
            let Some(authority) = unquote(authority) else { continue };
            let Some((host, port)) = authority.rsplit_once(':') else { continue };
            // An alternative on another host would need its own certificate checks: not used.
            if !host.is_empty() && !host.eq_ignore_ascii_case(origin_host) {
                continue;
            }
            let Ok(port) = port.parse::<u16>() else { continue };
            let expired = parts.any(|p| {
                p.split_once('=').is_some_and(|(k, v)| {
                    k.trim().eq_ignore_ascii_case("ma") && unquote(v).is_some_and(|v| v.trim() == "0")
                })
            });
            if port != 0 && !expired && found.is_none() {
                found = Some(port);
            }
        }
    }
    found
}

// ---------------------------------------------------------------- memory

/// One remembered verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Decision {
    pub use_h3: bool,
    /// Seconds since the Unix epoch.
    pub decided_at: u64,
}

impl Decision {
    fn fresh(&self, now: u64) -> bool {
        now >= self.decided_at && now - self.decided_at < REMEMBER.as_secs()
    }
}

fn unix(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// A missing or damaged file is the same as an empty one.
fn load_file(path: &Path) -> BTreeMap<String, Decision> {
    std::fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn store_file(path: &Path, entries: &BTreeMap<String, Decision>) -> std::io::Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".{}.tmp", std::process::id()));
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, serde_json::to_vec_pretty(entries).map_err(std::io::Error::other)?)?;
    // Replaces the old file in one step, so a reader never sees half a file.
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

#[derive(Default)]
struct MemoryInner {
    map: HashMap<String, Decision>,
    loaded: HashSet<PathBuf>,
}

/// Verdicts per `host:port`, kept for [`REMEMBER`]. Optionally backed by a JSON file.
#[derive(Default)]
pub struct Memory(Mutex<MemoryInner>);

impl Memory {
    pub fn new() -> Self {
        Self::default()
    }

    /// The process-wide memory used by every [`crate::HttpBackend`].
    pub fn global() -> &'static Memory {
        static GLOBAL: OnceLock<Memory> = OnceLock::new();
        GLOBAL.get_or_init(Memory::new)
    }

    /// `Some(use_h3)` while a verdict for `key` is still valid.
    pub fn lookup(&self, key: &str, now: SystemTime, file: Option<&Path>) -> Option<bool> {
        let now = unix(now);
        let mut g = self.0.lock().unwrap();
        if let Some(path) = file
            && !g.loaded.contains(path)
        {
            g.loaded.insert(path.to_path_buf());
            for (k, d) in load_file(path) {
                if g.map.get(&k).is_none_or(|old| old.decided_at < d.decided_at) {
                    g.map.insert(k, d);
                }
            }
        }
        match g.map.get(key) {
            Some(d) if d.fresh(now) => Some(d.use_h3),
            Some(_) => {
                g.map.remove(key);
                None
            }
            None => None,
        }
    }

    pub fn record(&self, key: &str, use_h3: bool, now: SystemTime, file: Option<&Path>) {
        let now = unix(now);
        let d = Decision { use_h3, decided_at: now };
        let mut g = self.0.lock().unwrap();
        g.map.insert(key.to_string(), d);
        if let Some(path) = file {
            g.loaded.insert(path.to_path_buf());
            let mut entries = load_file(path);
            entries.retain(|_, d| d.fresh(now));
            entries.insert(key.to_string(), d);
            if let Err(e) = store_file(path, &entries) {
                tracing::debug!("cannot save the HTTP/3 memory: {e}");
            }
        }
    }
}

// ---------------------------------------------------------------- state

/// Where the origin offers HTTP/3.
#[derive(Clone, PartialEq)]
pub(crate) struct Target {
    /// `host:port` of the origin: the key of the memory.
    key: String,
    host: url::Host<String>,
    /// UDP port from `Alt-Svc`.
    port: u16,
}

#[derive(Default)]
struct Meter {
    active: u32,
    conn_secs: f64,
    since: Option<Instant>,
    bytes: u64,
}

impl Meter {
    fn advance(&mut self) {
        let now = Instant::now();
        if let Some(s) = self.since {
            self.conn_secs += self.active as f64 * now.duration_since(s).as_secs_f64();
        }
        self.since = Some(now);
    }
    /// (bytes, connection-seconds) of the TCP workers so far.
    fn snapshot(&mut self) -> (u64, f64) {
        self.advance();
        (self.bytes, self.conn_secs)
    }
}

pub(crate) enum Plan {
    Tcp,
    /// HTTP/3 was chosen for this host.
    Use(Target),
    /// This range is the trial.
    Trial(Target, Trial),
}

/// Per-backend HTTP/3 state.
pub(crate) struct State {
    target: Mutex<Option<Target>>,
    trialing: AtomicBool,
    meter: Mutex<Meter>,
    client: Mutex<Option<Arc<Client>>>,
    clock: Option<Clock>,
    cache_file: Option<PathBuf>,
    accept_invalid_certs: bool,
    /// QUIC cannot go through an HTTP or SOCKS proxy.
    proxied: bool,
}

impl State {
    pub(crate) fn new(o: &crate::HttpOptions) -> Arc<Self> {
        let env_proxy = ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"]
            .iter()
            .any(|k| std::env::var_os(k).is_some_and(|v| !v.is_empty()));
        Arc::new(Self {
            target: Mutex::new(None),
            trialing: AtomicBool::new(false),
            meter: Mutex::new(Meter::default()),
            client: Mutex::new(None),
            clock: o.h3_clock.clone(),
            cache_file: o.h3_cache_file.clone(),
            accept_invalid_certs: o.accept_invalid_certs,
            proxied: o.proxy.is_some() || env_proxy,
        })
    }

    fn now(&self) -> SystemTime {
        self.clock.as_ref().map_or_else(SystemTime::now, |c| c())
    }

    /// Note what the probe response said about HTTP/3. `ranged` is false for
    /// anything that is not a plain file of known size served with ranges.
    pub(crate) fn advertise<'a>(&self, url: &Url, alt_svc: impl IntoIterator<Item = &'a str>, ranged: bool) {
        let target = (|| {
            if !ranged || self.proxied || url.scheme() != "https" || !url.username().is_empty() {
                return None;
            }
            if url.password().is_some() {
                return None;
            }
            let host = url.host()?.to_owned();
            let port = alt_svc_h3_port(alt_svc, url.host_str()?)?;
            Some(Target { key: format!("{}:{}", url.host_str()?, url.port_or_known_default()?), host, port })
        })();
        let mut g = self.target.lock().unwrap();
        if *g != target {
            *self.client.lock().unwrap() = None;
            *g = target;
        }
    }

    pub(crate) fn clear(&self) {
        *self.target.lock().unwrap() = None;
        *self.client.lock().unwrap() = None;
    }

    fn advertised(&self) -> bool {
        self.target.lock().unwrap().is_some()
    }

    /// Decide how a range of `len` bytes that does not start the file travels.
    pub(crate) fn plan(self: &Arc<Self>, len: u64) -> Plan {
        let Some(t) = self.target.lock().unwrap().clone() else { return Plan::Tcp };
        match Memory::global().lookup(&t.key, self.now(), self.cache_file.as_deref()) {
            Some(true) => Plan::Use(t),
            Some(false) => Plan::Tcp,
            None => {
                // A trial needs TCP workers to compare with: several segments at once.
                let base = {
                    let mut m = self.meter.lock().unwrap();
                    if m.active == 0 || len < MIN_TRIAL_LEN {
                        return Plan::Tcp;
                    }
                    m.snapshot()
                };
                if self.trialing.swap(true, Ordering::AcqRel) {
                    return Plan::Tcp;
                }
                let trial = Trial { st: self.clone(), key: t.key.clone(), started: Instant::now(), base, got: 0 };
                Plan::Trial(t, trial)
            }
        }
    }

    /// HTTP/3 stopped working for this host: use TCP from now on.
    pub(crate) fn demote(&self, t: &Target) {
        self.remember(&t.key, false);
    }

    fn remember(&self, key: &str, use_h3: bool) {
        tracing::debug!(host = key, use_h3, "HTTP/3 verdict");
        Memory::global().record(key, use_h3, self.now(), self.cache_file.as_deref());
        if !use_h3 {
            *self.client.lock().unwrap() = None;
        }
    }

    /// Count a TCP response body as one TCP worker for the comparison.
    pub(crate) fn metered(self: &Arc<Self>, inner: ByteStream) -> ByteStream {
        if !self.advertised() {
            return inner;
        }
        {
            let mut m = self.meter.lock().unwrap();
            m.advance();
            m.active += 1;
        }
        Box::pin(Metered { inner, st: self.clone() })
    }

    fn client(&self) -> Result<Arc<Client>, String> {
        let mut g = self.client.lock().unwrap();
        if let Some(c) = &*g {
            return Ok(c.clone());
        }
        let c = Arc::new(Client::new(self.accept_invalid_certs)?);
        *g = Some(c.clone());
        Ok(c)
    }

    /// One GET over HTTP/3. Errors are plain text: the caller decides between
    /// falling back and reporting.
    pub(crate) async fn get(&self, t: &Target, url: &Url, headers: http::HeaderMap) -> Result<Response, String> {
        let client = self.client()?;
        let mut clean = url.clone();
        clean.set_fragment(None);
        let uri: http::Uri = clean.as_str().parse().map_err(|e| format!("unusable URL: {e}"))?;
        loop {
            let (mut conn, reused) = match client.take_idle() {
                Some(c) => (c, true),
                None => {
                    let c = tokio::time::timeout(HANDSHAKE_TIMEOUT, client.connect(t))
                        .await
                        .map_err(|_| "the QUIC handshake timed out".to_string())??;
                    (c, false)
                }
            };
            let mut req = http::Request::new(());
            *req.uri_mut() = uri.clone();
            *req.headers_mut() = headers.clone();
            let sent = tokio::time::timeout(HEADERS_TIMEOUT, async {
                let mut s = conn.send.send_request(req).await?;
                s.finish().await?;
                let head = s.recv_response().await?;
                Ok::<_, h3::error::StreamError>((s, head))
            })
            .await;
            let (stream, head) = match sent {
                Ok(Ok(v)) => v,
                // A pooled connection may have gone stale: try once more on a new one.
                _ if reused => continue,
                Ok(Err(e)) => return Err(e.to_string()),
                Err(_) => return Err("no HTTP/3 response in time".to_string()),
            };
            let (parts, ()) = head.into_parts();
            let live = Live { stream, conn: Some(conn), client };
            return Ok(Response { status: parts.status, headers: parts.headers, body: body(live) });
        }
    }
}

struct Metered {
    inner: ByteStream,
    st: Arc<State>,
}

impl futures::Stream for Metered {
    type Item = ls_vfs::Result<Bytes>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let item = self.inner.as_mut().poll_next(cx);
        if let Poll::Ready(Some(Ok(b))) = &item {
            self.st.meter.lock().unwrap().bytes += b.len() as u64;
        }
        item
    }
}

impl Drop for Metered {
    fn drop(&mut self) {
        let mut m = self.st.meter.lock().unwrap();
        m.advance();
        m.active = m.active.saturating_sub(1);
    }
}

// ---------------------------------------------------------------- trial

pub(crate) enum Verdict {
    /// Keep measuring.
    Pending,
    /// The measurement is over and this stream may stay on HTTP/3.
    Keep,
    /// HTTP/3 lost: finish this range over TCP.
    Drop,
}

/// The measurement of one trial segment. Dropping it early (the engine may
/// stop reading when another worker takes the rest of the segment) judges what
/// was seen so far, or leaves the question open if that was too little.
pub(crate) struct Trial {
    st: Arc<State>,
    key: String,
    started: Instant,
    base: (u64, f64),
    got: u64,
}

impl Trial {
    /// `Some(h3 is faster)` if there is enough to compare.
    fn compare(&self, window_over: bool) -> Option<bool> {
        if !window_over && self.got < MIN_SAMPLE {
            return None;
        }
        let (bytes, secs) = self.st.meter.lock().unwrap().snapshot();
        let (d_bytes, d_secs) = (bytes - self.base.0, secs - self.base.1);
        let tcp = if d_secs >= MIN_REF_WINDOW {
            d_bytes as f64 / d_secs
        } else if secs >= MIN_REF_TOTAL {
            bytes as f64 / secs
        } else {
            return None;
        };
        let h3 = self.got as f64 / self.started.elapsed().as_secs_f64().max(0.001);
        tracing::debug!(host = %self.key, h3_bps = h3 as u64, tcp_bps = tcp as u64, "HTTP/3 trial");
        Some(h3 >= tcp * GAIN)
    }

    /// Count delivered bytes; decides once the window is over.
    pub(crate) fn add(&mut self, n: u64) -> Verdict {
        self.got += n;
        if self.started.elapsed() < WINDOW {
            return Verdict::Pending;
        }
        match self.compare(true) {
            Some(true) => {
                self.st.remember(&self.key, true);
                Verdict::Keep
            }
            Some(false) => {
                self.st.remember(&self.key, false);
                Verdict::Drop
            }
            // Nothing to compare with: the question stays open for a later segment.
            None => Verdict::Keep,
        }
    }

    /// The trial went wrong (QUIC error, stall, bad answer): remember "no".
    pub(crate) fn fail(self) {
        self.st.remember(&self.key, false);
    }

    /// The range is complete: judge it now if it was big enough.
    pub(crate) fn finish(self) {
        if let Some(v) = self.compare(false) {
            self.st.remember(&self.key, v);
        }
    }
}

impl Drop for Trial {
    fn drop(&mut self) {
        self.st.trialing.store(false, Ordering::Release);
    }
}

/// Holder that judges an unfinished trial when the stream is dropped.
pub(crate) struct TrialSlot(pub(crate) Option<Trial>);

impl Drop for TrialSlot {
    fn drop(&mut self) {
        if let Some(t) = self.0.take() {
            t.finish();
        }
    }
}

// ---------------------------------------------------------------- client

type SendRequest = h3::client::SendRequest<h3_quinn::OpenStreams, Bytes>;
type RequestStream = h3::client::RequestStream<h3_quinn::BidiStream<Bytes>, Bytes>;

pub(crate) struct Response {
    pub(crate) status: http::StatusCode,
    pub(crate) headers: http::HeaderMap,
    pub(crate) body: Body,
}

pub(crate) type Body = BoxStream<'static, Result<Bytes, String>>;

struct Conn {
    quic: quinn::Connection,
    send: SendRequest,
    idle_since: Instant,
}

impl Drop for Conn {
    fn drop(&mut self) {
        self.quic.close(0u32.into(), b"");
    }
}

struct Live {
    stream: RequestStream,
    conn: Option<Conn>,
    client: Arc<Client>,
}

impl Drop for Live {
    fn drop(&mut self) {
        // Whether the body was read to the end or abandoned, the connection
        // itself can serve another segment.
        if let Some(c) = self.conn.take() {
            self.client.put_back(c);
        }
    }
}

fn body(live: Live) -> Body {
    futures::stream::unfold(Some(live), |live| async move {
        let mut live = live?;
        let item = match live.stream.recv_data().await {
            Ok(Some(mut buf)) => Ok(Some(buf.copy_to_bytes(buf.remaining()))),
            Ok(None) => Ok(None),
            Err(e) => Err(e.to_string()),
        };
        match item {
            Ok(Some(b)) => Some((Ok(b), Some(live))),
            Ok(None) => None,
            Err(e) => Some((Err(e), None)),
        }
    })
    .boxed()
}

struct Client {
    config: quinn::ClientConfig,
    v4: Mutex<Option<quinn::Endpoint>>,
    v6: Mutex<Option<quinn::Endpoint>>,
    idle: Mutex<Vec<Conn>>,
}

#[derive(Debug)]
struct AcceptAnyCert(Arc<rustls::crypto::CryptoProvider>);

impl rustls::client::danger::ServerCertVerifier for AcceptAnyCert {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

impl Client {
    fn new(accept_invalid_certs: bool) -> Result<Self, String> {
        // The same provider reqwest uses for the TCP connections.
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let verifier: Arc<dyn rustls::client::danger::ServerCertVerifier> = if accept_invalid_certs {
            Arc::new(AcceptAnyCert(provider.clone()))
        } else {
            Arc::new(rustls_platform_verifier::Verifier::new(provider.clone()).map_err(|e| e.to_string())?)
        };
        let mut tls = rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|e| e.to_string())?
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth();
        tls.alpn_protocols = vec![b"h3".to_vec()];
        let quic = quinn::crypto::rustls::QuicClientConfig::try_from(tls).map_err(|e| e.to_string())?;
        let mut config = quinn::ClientConfig::new(Arc::new(quic));
        let mut transport = quinn::TransportConfig::default();
        transport.stream_receive_window(quinn::VarInt::from_u32(8 << 20));
        transport.max_idle_timeout(Some(quinn::VarInt::from_u32(30_000).into()));
        config.transport_config(Arc::new(transport));
        Ok(Self { config, v4: Mutex::new(None), v6: Mutex::new(None), idle: Mutex::new(Vec::new()) })
    }

    fn endpoint(&self, v6: bool) -> Result<quinn::Endpoint, String> {
        let mut g = if v6 { self.v6.lock().unwrap() } else { self.v4.lock().unwrap() };
        if let Some(e) = &*g {
            return Ok(e.clone());
        }
        let local: SocketAddr = if v6 { "[::]:0" } else { "0.0.0.0:0" }.parse().expect("literal address");
        let e = quinn::Endpoint::client(local).map_err(|e| format!("cannot open a UDP socket: {e}"))?;
        *g = Some(e.clone());
        Ok(e)
    }

    async fn connect(&self, t: &Target) -> Result<Conn, String> {
        let (addr, name) = match &t.host {
            url::Host::Ipv4(ip) => (SocketAddr::new(IpAddr::V4(*ip), t.port), ip.to_string()),
            url::Host::Ipv6(ip) => (SocketAddr::new(IpAddr::V6(*ip), t.port), ip.to_string()),
            url::Host::Domain(d) => {
                let addr = tokio::net::lookup_host((d.as_str(), t.port))
                    .await
                    .map_err(|e| format!("name lookup failed: {e}"))?
                    .next()
                    .ok_or("name lookup gave no address")?;
                (addr, d.clone())
            }
        };
        let endpoint = self.endpoint(addr.is_ipv6())?;
        let quic = endpoint
            .connect_with(self.config.clone(), addr, &name)
            .map_err(|e| e.to_string())?
            .await
            .map_err(|e| e.to_string())?;
        let (mut driver, send) =
            h3::client::new(h3_quinn::Connection::new(quic.clone())).await.map_err(|e| e.to_string())?;
        tokio::spawn(async move {
            let _ = std::future::poll_fn(|cx| driver.poll_close(cx)).await;
        });
        Ok(Conn { quic, send, idle_since: Instant::now() })
    }

    fn take_idle(&self) -> Option<Conn> {
        let mut g = self.idle.lock().unwrap();
        while let Some(c) = g.pop() {
            if c.quic.close_reason().is_none() && c.idle_since.elapsed() < IDLE_REUSE {
                return Some(c);
            }
        }
        None
    }

    fn put_back(&self, mut c: Conn) {
        let mut g = self.idle.lock().unwrap();
        if g.len() < MAX_IDLE_CONNECTIONS && c.quic.close_reason().is_none() {
            c.idle_since = Instant::now();
            g.push(c);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alt_svc_plain_and_other_port() {
        assert_eq!(alt_svc_h3_port(["h3=\":443\"; ma=86400"], "example.com"), Some(443));
        assert_eq!(alt_svc_h3_port(["h3=\":8443\""], "example.com"), Some(8443));
        assert_eq!(alt_svc_h3_port(["h3=:444"], "example.com"), Some(444));
    }

    #[test]
    fn alt_svc_several_entries() {
        let v = "h2=\":443\"; ma=3600, h3-29=\":443\"; ma=3600, h3=\":8443\"; ma=3600; persist=1, h3=\":9000\"";
        assert_eq!(alt_svc_h3_port([v], "example.com"), Some(8443));
        // Several header lines count as one list.
        assert_eq!(alt_svc_h3_port(["h2=\":443\"", "h3=\":50001\""], "example.com"), Some(50001));
        assert_eq!(alt_svc_h3_port(["h2=\":443\", h3-29=\":443\""], "example.com"), None);
    }

    #[test]
    fn alt_svc_quoted_values() {
        // Commas and semicolons inside quotes do not split entries.
        assert_eq!(alt_svc_h3_port(["x=\"a,b;c\"; y=\"1,2\", h3=\":7000\"; ma=\"60\""], "example.com"), Some(7000));
        assert_eq!(alt_svc_h3_port(["h3=\"\\:7001\""], "example.com"), Some(7001));
        assert_eq!(alt_svc_h3_port(["h3=\":7002\"; ma=0"], "example.com"), None);
        assert_eq!(alt_svc_h3_port(["h3=\":7002\"; ma=\"0\", h3=\":7003\""], "example.com"), Some(7003));
    }

    #[test]
    fn alt_svc_other_host_is_ignored() {
        assert_eq!(alt_svc_h3_port(["h3=\"alt.example.net:443\""], "example.com"), None);
        assert_eq!(alt_svc_h3_port(["h3=\"alt.example.net:443\", h3=\":8443\""], "example.com"), Some(8443));
        assert_eq!(alt_svc_h3_port(["h3=\"EXAMPLE.com:443\""], "example.com"), Some(443));
        assert_eq!(alt_svc_h3_port(["h3=\"[::1]:443\""], "[::1]"), Some(443));
    }

    #[test]
    fn alt_svc_clear_and_garbage() {
        assert_eq!(alt_svc_h3_port(["clear"], "example.com"), None);
        assert_eq!(alt_svc_h3_port(["h3=\":443\"", " Clear "], "example.com"), None);
        for junk in [
            "",
            ",",
            ";;;",
            "h3",
            "h3=",
            "h3=\"",
            "h3=\":\"",
            "h3=\":port\"",
            "h3=\":99999\"",
            "h3=\":0\"",
            "h3=\":443",
            "=\":443\"",
            "\u{fffd}\u{0}=\"",
            "h3=\":44\"3\"",
        ] {
            assert_eq!(alt_svc_h3_port([junk], "example.com"), None, "{junk:?}");
        }
        // Rubbish next to a good entry does not hide it.
        assert_eq!(alt_svc_h3_port(["???, h3=\":443\", =;"], "example.com"), Some(443));
    }

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    #[test]
    fn memory_expires_after_a_day() {
        let m = Memory::new();
        let t0 = 1_800_000_000;
        assert_eq!(m.lookup("h:443", at(t0), None), None);
        m.record("h:443", true, at(t0), None);
        m.record("other:443", false, at(t0), None);
        assert_eq!(m.lookup("h:443", at(t0 + 60), None), Some(true));
        assert_eq!(m.lookup("other:443", at(t0 + 86_399), None), Some(false));
        assert_eq!(m.lookup("h:8443", at(t0 + 60), None), None, "the port is part of the key");
        assert_eq!(m.lookup("h:443", at(t0 + 86_400), None), None, "expired");
        // A verdict from the future (the clock was set back) is not trusted.
        m.record("h:443", true, at(t0), None);
        assert_eq!(m.lookup("h:443", at(t0 - 10), None), None);
    }

    #[test]
    fn memory_file_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("state").join("h3.json");
        let t0 = 1_800_000_000;
        let a = Memory::new();
        a.record("fast.example:443", true, at(t0), Some(&file));
        a.record("slow.example:443", false, at(t0 + 5), Some(&file));
        // Not written to the file: no file was given.
        a.record("memory-only.example:443", true, at(t0), None);
        assert!(file.exists());
        assert!(std::fs::read_dir(file.parent().unwrap()).unwrap().count() == 1, "no temporary file left behind");

        // A new process reads the file.
        let b = Memory::new();
        assert_eq!(b.lookup("fast.example:443", at(t0 + 100), Some(&file)), Some(true));
        assert_eq!(b.lookup("slow.example:443", at(t0 + 100), Some(&file)), Some(false));
        assert_eq!(b.lookup("memory-only.example:443", at(t0 + 100), Some(&file)), None);
        // Without the file nothing is known.
        assert_eq!(Memory::new().lookup("fast.example:443", at(t0 + 100), None), None);

        // Expiry applies to loaded entries, and a later write drops expired ones.
        let c = Memory::new();
        assert_eq!(c.lookup("fast.example:443", at(t0 + 86_400), Some(&file)), None);
        assert_eq!(c.lookup("slow.example:443", at(t0 + 86_400), Some(&file)), Some(false));
        c.record("new.example:443", true, at(t0 + 86_402), Some(&file));
        let saved: BTreeMap<String, Decision> = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(saved.keys().collect::<Vec<_>>(), ["new.example:443", "slow.example:443"]);
        assert_eq!(saved["new.example:443"], Decision { use_h3: true, decided_at: t0 + 86_402 });
    }

    #[test]
    fn memory_tolerates_a_corrupt_or_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let t0 = 1_800_000_000;
        for (name, content) in [
            ("truncated.json", &b"{\"h:443\": {\"use_h3\": tr"[..]),
            ("binary.json", &[0u8, 159, 146, 150, 255][..]),
            ("wrong-shape.json", &b"[1, 2, 3]"[..]),
            ("empty.json", &b""[..]),
        ] {
            let file = dir.path().join(name);
            std::fs::write(&file, content).unwrap();
            let m = Memory::new();
            assert_eq!(m.lookup("h:443", at(t0), Some(&file)), None, "{name}");
            m.record("h:443", true, at(t0), Some(&file));
            assert_eq!(Memory::new().lookup("h:443", at(t0 + 1), Some(&file)), Some(true), "{name} is replaced");
        }
        let missing = dir.path().join("nope").join("deeper").join("h3.json");
        let m = Memory::new();
        assert_eq!(m.lookup("h:443", at(t0), Some(&missing)), None);
        m.record("h:443", false, at(t0), Some(&missing));
        assert_eq!(Memory::new().lookup("h:443", at(t0 + 1), Some(&missing)), Some(false));
    }
}
