//! HTTP(S) download source (BE-10, XFER-1, XFER-2, XFER-3, XFER-8, XFER-10; XFER-11 with feature `http3`).
//!
//! One backend instance represents one URL. Every `VPath` refers to that file.

use async_trait::async_trait;
use bytes::Bytes;
use futures::StreamExt;
use ls_vfs::*;
use reqwest::header::{self, HeaderMap, HeaderName, HeaderValue};
use reqwest::{Response, StatusCode};
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use url::Url;

pub use ls_vfs::META_SIZE_UNKNOWN;

#[derive(Clone, Default)]
pub struct HttpOptions {
    /// Extra request headers (e.g. from the browser extension).
    pub headers: Vec<(String, String)>,
    pub cookies: Option<String>,
    pub referer: Option<String>,
    pub user_agent: Option<String>,
    /// Used for Basic and Digest.
    pub username: Option<String>,
    pub password: Option<String>,
    pub bearer: Option<String>,
    /// `http://`, `https://` or `socks5://` proxy URL.
    pub proxy: Option<String>,
    pub accept_invalid_certs: bool,
    pub connect_timeout: Option<Duration>,
    /// Where to keep, across runs, whether a host is faster over HTTP/3
    /// (XFER-11). Without it the verdicts live only as long as the process.
    /// Unused unless the crate is built with the `http3` feature.
    pub h3_cache_file: Option<std::path::PathBuf>,
    /// Replaces the wall clock for the 24-hour HTTP/3 memory (tests).
    #[cfg(feature = "http3")]
    pub h3_clock: Option<crate::h3::Clock>,
}

impl std::fmt::Debug for HttpOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // SEC-2: never print credentials, cookies or header values.
        f.debug_struct("HttpOptions")
            .field("headers", &self.headers.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>())
            .field("cookies", &self.cookies.as_ref().map(|_| "<redacted>"))
            .field("username", &self.username)
            .field("proxy", &self.proxy.as_ref().map(|p| redact_url(p)))
            .finish_non_exhaustive()
    }
}

/// SEC-2: strip userinfo and query (signed-URL secrets) for logs and messages.
pub fn redact_url(u: &str) -> String {
    match Url::parse(u) {
        Ok(mut p) => {
            let _ = p.set_username("");
            let _ = p.set_password(None);
            if p.query().is_some() {
                p.set_query(Some("…"));
            }
            p.set_fragment(None);
            p.to_string()
        }
        Err(_) => "<invalid url>".into(),
    }
}

struct Probe {
    entry: Entry,
    /// The probe response, kept so the first segment costs no extra round trip.
    response: Option<Response>,
    last_modified: Option<String>,
}

struct Inner {
    original: Url,
    effective: Mutex<Url>,
    client: reqwest::Client,
    opts: HttpOptions,
    probe: tokio::sync::Mutex<Option<Probe>>,
    ranged: AtomicBool,
    probed_ok: AtomicBool,
    name: Mutex<String>,
    digest: Mutex<Option<digest_auth::WwwAuthenticateHeader>>,
    /// Set when the link is an HLS playlist: the parts to join (XFER-9).
    hls: Mutex<Option<Arc<Vec<crate::hls::Segment>>>>,
    caps_ranged: Capabilities,
    caps_plain: Capabilities,
    #[cfg(feature = "http3")]
    h3: Arc<crate::h3::State>,
}

#[derive(Clone)]
pub struct HttpBackend(Arc<Inner>);

fn caps(ranged: bool) -> Capabilities {
    let mut c = Capabilities::minimal();
    c.range_read = ranged;
    c.browse = false;
    c.writable = false;
    c.real_directories = false;
    c.max_connections_hint = if ranged { 16 } else { 1 };
    c.name_rules = NameRules::Object;
    c
}

impl HttpBackend {
    pub fn new(url: &str, opts: HttpOptions) -> Result<Self> {
        let url = Url::parse(url).map_err(|e| Error::new(ErrorKind::InvalidPath, format!("invalid URL: {e}")))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(Error::new(ErrorKind::InvalidPath, format!("unsupported URL scheme: {}", url.scheme())));
        }
        let mut b = reqwest::Client::builder()
            // XFER-10: every parallel segment gets its own TCP connection.
            // Multiplexing ranges over one HTTP/2 connection shares one
            // congestion window and gains little.
            .http1_only()
            .pool_max_idle_per_host(32)
            .connect_timeout(opts.connect_timeout.unwrap_or(Duration::from_secs(20)))
            .tcp_nodelay(true)
            .user_agent(user_agent(&opts));
        if opts.accept_invalid_certs {
            b = b.danger_accept_invalid_certs(true);
        }
        if let Some(p) = &opts.proxy {
            b = b.proxy(
                reqwest::Proxy::all(p)
                    .map_err(|e| Error::new(ErrorKind::InvalidPath, format!("invalid proxy: {e}")))?,
            );
        }
        let client = b.build().map_err(|e| Error::other(format!("cannot set up HTTP client: {e}")))?;
        let name = name_from_url(&url);
        Ok(Self(Arc::new(Inner {
            #[cfg(feature = "http3")]
            h3: crate::h3::State::new(&opts),
            effective: Mutex::new(url.clone()),
            original: url,
            client,
            opts,
            probe: tokio::sync::Mutex::new(None),
            ranged: AtomicBool::new(true),
            probed_ok: AtomicBool::new(false),
            name: Mutex::new(name),
            digest: Mutex::new(None),
            hls: Mutex::new(None),
            caps_ranged: caps(true),
            caps_plain: caps(false),
        })))
    }

    /// File name suggested by the server or the URL, safe to use as one path component.
    pub fn suggested_name(&self) -> String {
        self.0.name.lock().unwrap().clone()
    }
    pub fn url(&self) -> String {
        self.0.original.to_string()
    }

    fn base_headers(&self, url: &Url) -> HeaderMap {
        let o = &self.0.opts;
        let mut h = HeaderMap::new();
        // XFER-3: offsets must refer to real file bytes.
        h.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("identity"));
        h.insert(header::ACCEPT, HeaderValue::from_static("*/*"));
        for (k, v) in &o.headers {
            if let (Ok(k), Ok(v)) = (HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(v)) {
                // Never let caller headers override range handling.
                if k != header::RANGE && k != header::IF_RANGE && k != header::ACCEPT_ENCODING && k != header::HOST {
                    h.insert(k, v);
                }
            }
        }
        // Credentials and cookies go only to the origin they were given for.
        let same_origin = url.origin() == self.0.original.origin();
        if same_origin {
            if let Some(c) = &o.cookies
                && let Ok(v) = HeaderValue::from_str(c)
            {
                h.insert(header::COOKIE, v);
            }
            if let Some(t) = &o.bearer
                && let Ok(v) = HeaderValue::from_str(&format!("Bearer {t}"))
            {
                h.insert(header::AUTHORIZATION, v);
            }
        }
        if let Some(r) = &o.referer
            && let Ok(v) = HeaderValue::from_str(r)
        {
            h.insert(header::REFERER, v);
        }
        h
    }

    /// Headers of one request: the base set, then `extra`, then the answer to an auth challenge.
    fn request_headers(&self, url: &Url, extra: &[(HeaderName, String)], auth: Option<String>) -> HeaderMap {
        let mut h = self.base_headers(url);
        for (k, v) in extra {
            if let Ok(v) = HeaderValue::from_str(v) {
                h.insert(k.clone(), v);
            }
        }
        if let Some(a) = auth
            && let Ok(v) = HeaderValue::from_str(&a)
        {
            h.insert(header::AUTHORIZATION, v);
        }
        h
    }

    /// User name and password, if `url` is the origin they were given for.
    fn credentials(&self, url: &Url) -> Option<(String, String)> {
        let o = &self.0.opts;
        let same_origin = url.origin() == self.0.original.origin();
        match (&o.username, same_origin) {
            (Some(u), true) => Some((u.clone(), o.password.clone().unwrap_or_default())),
            _ => None,
        }
    }

    /// Answer the Digest challenge we hold, if any.
    fn digest_answer(&self, url: &Url, user: &str, pass: &str) -> Option<String> {
        let uri = match url.query() {
            Some(q) => format!("{}?{q}", url.path()),
            None => url.path().to_string(),
        };
        let mut g = self.0.digest.lock().unwrap();
        let prompt = g.as_mut()?;
        let ctx = digest_auth::AuthContext::new(user, pass, uri.as_str());
        prompt.respond(&ctx).ok().map(|a| a.to_string())
    }

    /// The `Authorization` value that answers a 401, if we can give one.
    fn challenge_answer(&self, url: &Url, challenges: &[String], user: &str, pass: &str) -> Option<String> {
        if let Some(d) = challenges.iter().find(|c| c.to_ascii_lowercase().starts_with("digest"))
            && let Ok(parsed) = digest_auth::parse(d)
        {
            *self.0.digest.lock().unwrap() = Some(parsed);
            if let Some(a) = self.digest_answer(url, user, pass) {
                return Some(a);
            }
        }
        if challenges.iter().any(|c| c.to_ascii_lowercase().starts_with("basic")) || challenges.is_empty() {
            return Some(format!("Basic {}", base64(format!("{user}:{pass}").as_bytes())));
        }
        None
    }

    /// Send a GET, answering Basic/Digest challenges (BE-10).
    async fn get(&self, url: &Url, extra: &[(HeaderName, String)]) -> Result<Response> {
        let build =
            |auth: Option<String>| self.0.client.get(url.clone()).headers(self.request_headers(url, extra, auth));
        let creds = self.credentials(url);
        // Pre-emptively answer when we already hold a challenge.
        let first_auth = creds.as_ref().and_then(|(u, p)| self.digest_answer(url, u, p));
        let resp = build(first_auth).send().await.map_err(map_reqwest)?;
        if resp.status() != StatusCode::UNAUTHORIZED {
            return Ok(resp);
        }
        let Some((user, pass)) = creds else { return Ok(resp) };
        let challenges: Vec<String> = resp
            .headers()
            .get_all(header::WWW_AUTHENTICATE)
            .iter()
            .filter_map(|v| v.to_str().ok().map(str::to_string))
            .collect();
        match self.challenge_answer(url, &challenges, &user, &pass) {
            Some(a) => build(Some(a)).send().await.map_err(map_reqwest),
            None => Ok(resp),
        }
    }

    fn status_error(&self, st: StatusCode, resp: &Response) -> Error {
        let retry_after =
            resp.headers().get(header::RETRY_AFTER).and_then(|v| v.to_str().ok()).and_then(parse_retry_after);
        let shown = redact_url(resp.url().as_str());
        let kind = match st.as_u16() {
            401 | 407 => ErrorKind::Auth,
            // XFER-8: a link that worked and now refuses has expired.
            403 | 410 if self.0.probed_ok.load(Ordering::Relaxed) => ErrorKind::LinkExpired,
            403 => ErrorKind::PermissionDenied,
            404 | 410 => ErrorKind::NotFound,
            416 => ErrorKind::RangeNotSupported,
            429 | 503 => ErrorKind::Throttled,
            408 | 425 | 500..=599 => ErrorKind::Transient,
            _ => ErrorKind::Other,
        };
        let what = match kind {
            ErrorKind::Auth => "the server asked for a sign-in".to_string(),
            ErrorKind::LinkExpired => "the download link has expired".to_string(),
            ErrorKind::Throttled => "the server asked us to slow down".to_string(),
            _ => format!("server answered {st}"),
        };
        Error::new(kind, format!("{what} ({shown})")).with_retry_after(retry_after)
    }

    /// XFER-1: probe with `GET Range: bytes=0-` rather than trusting HEAD.
    async fn probe(&self, url: &Url) -> Result<Probe> {
        let resp = self.get(url, &[(header::RANGE, "bytes=0-".into())]).await?;
        let st = resp.status();
        if !st.is_success() {
            return Err(self.status_error(st, &resp));
        }
        if crate::hls::looks_like_playlist(
            resp.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()),
            resp.url(),
        ) {
            return self.probe_hls(resp).await;
        }
        *self.0.hls.lock().unwrap() = None;
        let h = resp.headers();
        let encoded = h
            .get(header::CONTENT_ENCODING)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| !v.eq_ignore_ascii_case("identity"));
        let total = if st == StatusCode::PARTIAL_CONTENT {
            h.get(header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(parse_content_range)
                .filter(|(s, _, _)| *s == 0)
                .and_then(|(_, _, t)| t)
        } else {
            None
        };
        let ranged = total.is_some() && !encoded;
        let size = if ranged {
            total
        } else if encoded {
            None
        } else {
            h.get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<u64>().ok())
        };
        let etag = h.get(header::ETAG).and_then(|v| v.to_str().ok()).map(str::to_string);
        let last_modified = h.get(header::LAST_MODIFIED).and_then(|v| v.to_str().ok()).map(str::to_string);
        let mtime_ms = last_modified
            .as_deref()
            .and_then(|v| httpdate::parse_http_date(v).ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64);
        let name = h
            .get(header::CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok())
            .and_then(name_from_disposition)
            .unwrap_or_else(|| name_from_url(resp.url()));
        let name = safe_name(&name);
        let mut e = Entry::file(VPath::parse(&name).unwrap_or_default(), size.unwrap_or(0));
        e.etag = etag;
        e.mtime_ms = mtime_ms;
        e.content_type = h.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).map(str::to_string);
        if size.is_none() {
            e.metadata.insert(META_SIZE_UNKNOWN.into(), "1".into());
        }
        self.0.ranged.store(ranged, Ordering::Relaxed);
        // XFER-11: only a plain ranged file of known size is ever fetched over HTTP/3.
        #[cfg(feature = "http3")]
        self.0.h3.advertise(resp.url(), h.get_all("alt-svc").iter().filter_map(|v| v.to_str().ok()), ranged);
        *self.0.name.lock().unwrap() = name;
        *self.0.effective.lock().unwrap() = resp.url().clone();
        self.0.probed_ok.store(true, Ordering::Relaxed);
        Ok(Probe { entry: e, response: Some(resp), last_modified })
    }

    /// Read a whole response into memory, refusing anything over `cap`.
    async fn body_bytes(resp: Response, cap: usize) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        let mut body = resp.bytes_stream();
        while let Some(chunk) = body.next().await {
            let chunk = chunk.map_err(map_reqwest)?;
            if out.len() + chunk.len() > cap {
                return Err(Error::other("the server sent more data than expected"));
            }
            out.extend_from_slice(&chunk);
        }
        Ok(out)
    }

    /// Fetch one resource of a stream, optionally a byte range of it.
    async fn fetch_bytes(&self, url: &Url, range: Option<(u64, u64)>, cap: usize) -> Result<Vec<u8>> {
        let mut extra = Vec::new();
        if let Some((off, len)) = range {
            extra.push((header::RANGE, format!("bytes={off}-{}", off.saturating_add(len.saturating_sub(1)))));
        }
        let resp = self.get(url, &extra).await?;
        let st = resp.status();
        if !st.is_success() {
            return Err(self.status_error(st, &resp));
        }
        let mut data = Self::body_bytes(resp, cap).await?;
        if let Some((off, len)) = range
            && st != StatusCode::PARTIAL_CONTENT
        {
            // The server sent the whole resource: cut our part out of it.
            let end = off.checked_add(len).and_then(|e| usize::try_from(e).ok()).filter(|e| *e <= data.len());
            let Some(end) = end else {
                return Err(Error::other("a part of the stream is shorter than the playlist says"));
            };
            // `off <= end`, so it fits as well.
            data = data[off as usize..end].to_vec();
        }
        Ok(data)
    }

    /// XFER-9: the link is a playlist. Work out the parts; the file's size is not known in advance.
    async fn probe_hls(&self, resp: Response) -> Result<Probe> {
        let first_url = resp.url().clone();
        let mut url = first_url.clone();
        let mut text = Self::body_bytes(resp, 8 << 20).await?;
        let mut depth = 0;
        let (segments, fmp4) = loop {
            match crate::hls::parse(&String::from_utf8_lossy(&text), &url)? {
                crate::hls::Playlist::Media { segments, fmp4 } => break (segments, fmp4),
                crate::hls::Playlist::Master(variants) => {
                    depth += 1;
                    if depth > 2 {
                        return Err(Error::unsupported("this playlist is nested too deeply"));
                    }
                    // Best quality first; fall back to the next one if it cannot be fetched.
                    let mut last = Error::other("the playlist lists no streams");
                    let mut found = None;
                    for v in variants {
                        match self.fetch_bytes(&v, None, 8 << 20).await {
                            Ok(t) => {
                                found = Some((v, t));
                                break;
                            }
                            Err(e) => last = e,
                        }
                    }
                    let Some((v, t)) = found else { return Err(last) };
                    url = v;
                    text = t;
                }
            }
        };
        let from_url = name_from_url(&first_url);
        let stem = from_url.strip_suffix(".m3u8").or_else(|| from_url.strip_suffix(".M3U8")).unwrap_or(&from_url);
        let stem =
            if stem.is_empty() || stem == "index" || stem == "master" || stem == "playlist" { "video" } else { stem };
        let name = safe_name(&format!("{stem}.{}", if fmp4 { "mp4" } else { "ts" }));
        let mut e = Entry::file(VPath::parse(&name).unwrap_or_default(), 0);
        e.content_type = Some(if fmp4 { "video/mp4" } else { "video/mp2t" }.to_string());
        e.metadata.insert(META_SIZE_UNKNOWN.into(), "1".into());
        *self.0.hls.lock().unwrap() = Some(Arc::new(segments));
        self.0.ranged.store(false, Ordering::Relaxed);
        #[cfg(feature = "http3")]
        self.0.h3.clear();
        *self.0.name.lock().unwrap() = name;
        *self.0.effective.lock().unwrap() = first_url;
        self.0.probed_ok.store(true, Ordering::Relaxed);
        Ok(Probe { entry: e, response: None, last_modified: None })
    }

    async fn hls_segment(
        &self,
        seg: &crate::hls::Segment,
        keys: &tokio::sync::Mutex<std::collections::HashMap<Url, Arc<Vec<u8>>>>,
    ) -> Result<Bytes> {
        let mut attempt = 0u32;
        loop {
            let r = async {
                let data = self.fetch_bytes(&seg.uri, seg.range, 512 << 20).await?;
                let Some(key) = &seg.key else { return Ok(data) };
                let cached = keys.lock().await.get(&key.uri).cloned();
                let k = match cached {
                    Some(k) => k,
                    None => {
                        let k = Arc::new(self.fetch_bytes(&key.uri, None, 4096).await?);
                        keys.lock().await.insert(key.uri.clone(), k.clone());
                        k
                    }
                };
                crate::hls::decrypt(&k, &seg.iv(), &data)
            }
            .await;
            match r {
                Ok(d) => return Ok(Bytes::from(d)),
                // The joined file cannot be resumed part-way, so retry each part here.
                Err(e) if e.is_retryable() && attempt < 4 => {
                    attempt += 1;
                    tokio::time::sleep(Duration::from_millis(400 << attempt)).await;
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// The parts in order, fetched a few at a time.
    fn hls_stream(&self, plan: Arc<Vec<crate::hls::Segment>>) -> ByteStream {
        let me = self.clone();
        let keys = Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new()));
        futures::stream::iter((0..plan.len()).collect::<Vec<_>>())
            .map(move |i| {
                let (me, keys, plan) = (me.clone(), keys.clone(), plan.clone());
                async move { me.hls_segment(&plan[i], &keys).await }
            })
            .buffered(6)
            .boxed()
    }

    /// A TCP response body as the stream of one range.
    fn tcp_stream(&self, resp: Response, len: u64) -> ByteStream {
        let s = body_stream(resp, len);
        #[cfg(feature = "http3")]
        let s = self.0.h3.metered(s);
        s
    }

    /// `Range` and `If-Range` for one range request.
    fn range_headers(
        r: &Range<u64>,
        open_ended: bool,
        pin: &VersionPin,
        last_modified: Option<&str>,
    ) -> Vec<(HeaderName, String)> {
        let mut extra = Vec::new();
        let range = if open_ended {
            format!("bytes={}-", r.start)
        } else {
            format!("bytes={}-{}", r.start, r.end.saturating_sub(1))
        };
        extra.push((header::RANGE, range));
        // XFER-2: pin every later request to the same version.
        if let Some(v) = pin.etag.as_ref().filter(|e| !e.starts_with("W/")) {
            extra.push((header::IF_RANGE, v.clone()));
        } else if let Some(lm) = last_modified {
            extra.push((header::IF_RANGE, lm.to_string()));
        }
        extra
    }

    /// One range over its own TCP connection (XFER-10).
    async fn tcp_range(
        &self,
        r: Range<u64>,
        pin: &VersionPin,
        ranged: bool,
        last_modified: Option<&str>,
        unknown: bool,
        len: u64,
    ) -> Result<ByteStream> {
        let mut tried_original = false;
        loop {
            let url = self.0.effective.lock().unwrap().clone();
            let extra = if ranged {
                Self::range_headers(&r, r.end == u64::MAX || unknown, pin, last_modified)
            } else {
                Vec::new()
            };
            let resp = self.get(&url, &extra).await?;
            let st = resp.status();
            if (st == StatusCode::FORBIDDEN || st == StatusCode::GONE) && !tried_original && url != self.0.original {
                // The redirect target may be a short-lived signed URL: follow
                // the original link again once before reporting expiry.
                tried_original = true;
                let was = self.0.probed_ok.swap(false, Ordering::Relaxed);
                let again = self.get(&self.0.original, &[(header::RANGE, "bytes=0-0".into())]).await;
                self.0.probed_ok.store(was, Ordering::Relaxed);
                if let Ok(a) = again
                    && a.status().is_success()
                {
                    *self.0.effective.lock().unwrap() = a.url().clone();
                    continue;
                }
                return Err(self.status_error(st, &resp));
            }
            if st == StatusCode::PARTIAL_CONTENT {
                let cr = resp
                    .headers()
                    .get(header::CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok())
                    .and_then(parse_content_range);
                match cr {
                    Some((s, _, _)) if s == r.start => return Ok(self.tcp_stream(resp, len)),
                    _ => return Err(wrong_range()),
                }
            }
            if st == StatusCode::OK {
                if r.start == 0 {
                    return Ok(self.tcp_stream(resp, len));
                }
                return Err(full_body_instead_of_range(pin, last_modified));
            }
            return Err(self.status_error(st, &resp));
        }
    }

    /// The headers of the TCP path, in the form HTTP/3 needs.
    #[cfg(feature = "http3")]
    fn h3_headers(&self, url: &Url, extra: &[(HeaderName, String)], auth: Option<String>) -> HeaderMap {
        let mut h = self.request_headers(url, extra, auth);
        // Connection-specific fields are not allowed in HTTP/3 (RFC 9114 §4.2).
        for k in ["connection", "keep-alive", "proxy-connection", "transfer-encoding", "upgrade", "te", "host"] {
            h.remove(k);
        }
        if !h.contains_key(header::USER_AGENT)
            && let Ok(v) = HeaderValue::from_str(&user_agent(&self.0.opts))
        {
            h.insert(header::USER_AGENT, v);
        }
        h
    }

    /// The HTTP/3 counterpart of [`Self::get`].
    #[cfg(feature = "http3")]
    async fn h3_get(
        &self,
        t: &crate::h3::Target,
        url: &Url,
        extra: &[(HeaderName, String)],
    ) -> std::result::Result<crate::h3::Response, String> {
        let creds = self.credentials(url);
        let first_auth = creds.as_ref().and_then(|(u, p)| self.digest_answer(url, u, p));
        let resp = self.0.h3.get(t, url, self.h3_headers(url, extra, first_auth)).await?;
        if resp.status != StatusCode::UNAUTHORIZED {
            return Ok(resp);
        }
        let Some((user, pass)) = creds else { return Ok(resp) };
        let challenges: Vec<String> = resp
            .headers
            .get_all(header::WWW_AUTHENTICATE)
            .iter()
            .filter_map(|v| v.to_str().ok().map(str::to_string))
            .collect();
        match self.challenge_answer(url, &challenges, &user, &pass) {
            Some(a) => self.0.h3.get(t, url, self.h3_headers(url, extra, Some(a))).await,
            None => Ok(resp),
        }
    }

    /// XFER-11: fetch this range over HTTP/3 if the host is known to be faster
    /// that way, or as the trial. `None` means: use TCP.
    #[cfg(feature = "http3")]
    async fn h3_range(
        &self,
        r: &Range<u64>,
        pin: &VersionPin,
        last_modified: &Option<String>,
    ) -> Result<Option<ByteStream>> {
        use crate::h3::Plan;
        let (target, trial) = match self.0.h3.plan(r.end - r.start) {
            Plan::Tcp => return Ok(None),
            Plan::Use(t) => (t, None),
            Plan::Trial(t, trial) => (t, Some(trial)),
        };
        let url = self.0.effective.lock().unwrap().clone();
        let extra = Self::range_headers(r, false, pin, last_modified.as_deref());
        let resp = self.h3_get(&target, &url, &extra).await;
        let starts_right = |resp: &crate::h3::Response| {
            resp.headers
                .get(header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(parse_content_range)
                .is_some_and(|(s, _, _)| s == r.start)
        };
        let body = match (resp, trial) {
            // During the trial anything but the right answer means TCP, silently.
            (Ok(resp), Some(trial)) if resp.status == StatusCode::PARTIAL_CONTENT && starts_right(&resp) => {
                (resp.body, Some(trial))
            }
            (resp, Some(trial)) => {
                if let Err(e) = resp {
                    tracing::debug!("HTTP/3 trial failed: {e}");
                }
                trial.fail();
                return Ok(None);
            }
            // UDP is blocked now: fall back at once and stop using HTTP/3 for this host.
            (Err(e), None) => {
                tracing::debug!("HTTP/3 failed, back to TCP: {e}");
                self.0.h3.demote(&target);
                return Ok(None);
            }
            // HTTP/3 is the chosen transport: the same answers as over TCP (XFER-2).
            (Ok(resp), None) => match resp.status {
                StatusCode::PARTIAL_CONTENT if starts_right(&resp) => (resp.body, None),
                StatusCode::PARTIAL_CONTENT => return Err(wrong_range()),
                StatusCode::OK => return Err(full_body_instead_of_range(pin, last_modified.as_deref())),
                // TCP reports every other status, with its own handling of expired links.
                _ => return Ok(None),
            },
        };
        Ok(Some(self.h3_stream(body.0, body.1, r.clone(), pin.clone(), last_modified.clone())))
    }

    /// The body of an HTTP/3 range. While `trial` is running, any failure
    /// continues the range over TCP from where it stopped.
    #[cfg(feature = "http3")]
    fn h3_stream(
        &self,
        body: crate::h3::Body,
        trial: Option<crate::h3::Trial>,
        r: Range<u64>,
        pin: VersionPin,
        last_modified: Option<String>,
    ) -> ByteStream {
        use crate::h3::{STALL_TIMEOUT, TrialSlot, Verdict};
        enum Src {
            H3(crate::h3::Body),
            Tcp(ByteStream),
            Fallback,
            Done,
        }
        struct St {
            me: HttpBackend,
            src: Src,
            trial: TrialSlot,
            pos: u64,
            end: u64,
            pin: VersionPin,
            last_modified: Option<String>,
        }
        let st = St {
            me: self.clone(),
            src: Src::H3(body),
            trial: TrialSlot(trial),
            pos: r.start,
            end: r.end,
            pin,
            last_modified,
        };
        futures::stream::unfold(st, |mut st| async move {
            loop {
                match &mut st.src {
                    Src::Done => return None,
                    Src::Tcp(s) => {
                        let item = s.next().await?;
                        return Some((item, st));
                    }
                    Src::Fallback => {
                        let r = st.pos..st.end;
                        let len = st.end - st.pos;
                        match st.me.tcp_range(r, &st.pin, true, st.last_modified.as_deref(), false, len).await {
                            Ok(s) => st.src = Src::Tcp(s),
                            Err(e) => {
                                st.src = Src::Done;
                                return Some((Err(e), st));
                            }
                        }
                    }
                    Src::H3(body) => {
                        if st.pos >= st.end {
                            return None;
                        }
                        let item = if st.trial.0.is_some() {
                            tokio::time::timeout(STALL_TIMEOUT, body.next())
                                .await
                                .unwrap_or_else(|_| Some(Err("no data".to_string())))
                        } else {
                            body.next().await
                        };
                        let failure = match item {
                            Some(Ok(b)) => {
                                let take = (b.len() as u64).min(st.end - st.pos);
                                st.pos += take;
                                match st.trial.0.as_mut().map(|t| t.add(take)) {
                                    Some(Verdict::Pending) if st.pos >= st.end => {
                                        if let Some(t) = st.trial.0.take() {
                                            t.finish();
                                        }
                                    }
                                    Some(Verdict::Pending) | None => {}
                                    Some(Verdict::Keep) => drop(st.trial.0.take()),
                                    Some(Verdict::Drop) => {
                                        drop(st.trial.0.take());
                                        st.src = if st.pos < st.end { Src::Fallback } else { Src::Done };
                                    }
                                }
                                return Some((Ok(b.slice(..take as usize)), st));
                            }
                            Some(Err(e)) => e,
                            None => "the response ended early".to_string(),
                        };
                        match st.trial.0.take() {
                            Some(t) => {
                                tracing::debug!("HTTP/3 trial failed: {failure}");
                                t.fail();
                                st.src = Src::Fallback;
                            }
                            None => {
                                st.src = Src::Done;
                                return Some((Err(Error::transient(format!("network error: HTTP/3: {failure}"))), st));
                            }
                        }
                    }
                }
            }
        })
        .boxed()
    }

    /// XFER-8: swap in a refreshed link. Accepted only if it is the same file.
    pub async fn renew(&self, new_url: &str) -> Result<()> {
        let url = Url::parse(new_url).map_err(|e| Error::new(ErrorKind::InvalidPath, format!("invalid URL: {e}")))?;
        let old = self.0.probe.lock().await.as_ref().map(|p| p.entry.clone());
        let was_ok = self.0.probed_ok.swap(false, Ordering::Relaxed);
        let fresh = self.probe(&url).await;
        let fresh = match fresh {
            Ok(f) => f,
            Err(e) => {
                self.0.probed_ok.store(was_ok, Ordering::Relaxed);
                return Err(e);
            }
        };
        if let Some(old) = old {
            let same = old.size == fresh.entry.size
                && match (&old.etag, &fresh.entry.etag) {
                    (Some(a), Some(b)) => a == b,
                    _ => old.mtime_ms == fresh.entry.mtime_ms,
                };
            if !same {
                return Err(Error::new(
                    ErrorKind::Changed,
                    "the refreshed link points to a different file (size or version differs); restart the download to use it",
                ));
            }
        }
        *self.0.probe.lock().await = Some(fresh);
        Ok(())
    }
}

#[async_trait]
impl Backend for HttpBackend {
    fn capabilities(&self) -> &Capabilities {
        if self.0.ranged.load(Ordering::Relaxed) { &self.0.caps_ranged } else { &self.0.caps_plain }
    }
    fn endpoint_id(&self) -> String {
        format!("http:{}", self.0.original.host_str().unwrap_or(""))
    }
    fn display_name(&self) -> String {
        format!("{}://{}", self.0.original.scheme(), self.0.original.host_str().unwrap_or(""))
    }

    async fn stat(&self, _p: &VPath) -> Result<Entry> {
        let mut g = self.0.probe.lock().await;
        if let Some(p) = g.as_ref() {
            return Ok(p.entry.clone());
        }
        let p = self.probe(&self.0.original).await?;
        let e = p.entry.clone();
        *g = Some(p);
        Ok(e)
    }

    fn list(&self, _p: &VPath, _recursive: bool) -> EntryStream {
        futures::stream::iter(vec![Err(Error::unsupported("browsing over HTTP"))]).boxed()
    }

    async fn read_range(&self, _p: &VPath, r: Range<u64>, pin: &VersionPin) -> Result<ByteStream> {
        // A resumed job may read before it has looked at the link again.
        if self.0.probe.lock().await.is_none() && self.0.original.path().to_ascii_lowercase().ends_with(".m3u8") {
            self.stat(_p).await?;
        }
        let plan = self.0.hls.lock().unwrap().clone();
        if let Some(plan) = plan {
            if r.start != 0 {
                return Err(Error::new(
                    ErrorKind::RangeNotSupported,
                    "a stream download cannot continue part-way; it starts again from the beginning",
                ));
            }
            return Ok(self.hls_stream(plan));
        }
        let ranged = self.0.ranged.load(Ordering::Relaxed);
        // Reuse the probe response for the first segment (XFER-1).
        let (kept, last_modified, unknown) = {
            let mut g = self.0.probe.lock().await;
            match g.as_mut() {
                Some(p) => {
                    let ok = pin.is_empty() || pin.matches(&p.entry);
                    if !ok {
                        return Err(Error::new(ErrorKind::Changed, "the file changed on the server"));
                    }
                    let kept = if r.start == 0 { p.response.take() } else { None };
                    (kept, p.last_modified.clone(), p.entry.metadata.contains_key(META_SIZE_UNKNOWN))
                }
                None => (None, None, false),
            }
        };
        let len = if unknown { u64::MAX } else { r.end.saturating_sub(r.start) };
        if let Some(resp) = kept {
            return Ok(self.tcp_stream(resp, len));
        }
        if !ranged && r.start != 0 {
            return Err(Error::new(ErrorKind::RangeNotSupported, "the server does not support resuming or ranges"));
        }
        #[cfg(feature = "http3")]
        if ranged
            && !unknown
            && r.start != 0
            && r.start < r.end
            && r.end != u64::MAX
            && let Some(s) = self.h3_range(&r, pin, &last_modified).await?
        {
            return Ok(s);
        }
        self.tcp_range(r, pin, ranged, last_modified.as_deref(), unknown, len).await
    }

    async fn begin_write(&self, _p: &VPath, _o: WriteOptions) -> Result<Box<dyn PartWriter>> {
        Err(Error::unsupported("uploading over HTTP"))
    }
    async fn mkdir(&self, _p: &VPath) -> Result<()> {
        Err(Error::unsupported("folders over HTTP"))
    }
    async fn delete(&self, items: &[DeleteItem]) -> Vec<Result<()>> {
        items.iter().map(|_| Err(Error::unsupported("deleting over HTTP"))).collect()
    }
}

fn body_stream(resp: Response, len: u64) -> ByteStream {
    let mut left = len;
    resp.bytes_stream()
        .map(|c| c.map_err(map_reqwest))
        .take_while(move |_| futures::future::ready(left > 0))
        .map(move |c: Result<Bytes>| {
            c.map(|b| {
                let take = (b.len() as u64).min(left) as usize;
                left -= take as u64;
                b.slice(..take)
            })
        })
        .boxed()
}

fn user_agent(o: &HttpOptions) -> String {
    o.user_agent.clone().unwrap_or_else(|| concat!("LumiereSync/", env!("CARGO_PKG_VERSION")).to_string())
}

fn wrong_range() -> Error {
    Error::new(ErrorKind::RangeNotSupported, "the server answered with the wrong range")
}

/// A full body in answer to If-Range means the validator no longer matches.
fn full_body_instead_of_range(pin: &VersionPin, last_modified: Option<&str>) -> Error {
    if pin.is_strong() || last_modified.is_some() {
        Error::new(ErrorKind::Changed, "the file changed on the server")
    } else {
        Error::new(ErrorKind::RangeNotSupported, "the server ignored the range request")
    }
}

fn map_reqwest(e: reqwest::Error) -> Error {
    let msg = {
        // reqwest includes the full URL in its messages: strip it (SEC-2).
        let e2 = e.without_url();
        let mut s = e2.to_string();
        let mut src: Option<&dyn std::error::Error> = std::error::Error::source(&e2);
        while let Some(x) = src {
            s.push_str(": ");
            s.push_str(&x.to_string());
            src = x.source();
        }
        s
    };
    let lower = msg.to_ascii_lowercase();
    let kind = if lower.contains("certificate") || lower.contains("invalid peer") {
        ErrorKind::Untrusted
    } else if lower.contains("redirect") || lower.contains("builder") {
        ErrorKind::Other
    } else {
        ErrorKind::Transient
    };
    Error::new(kind, format!("network error: {msg}"))
}

fn parse_retry_after(v: &str) -> Option<u64> {
    if let Ok(n) = v.trim().parse::<u64>() {
        return Some(n);
    }
    let t = httpdate::parse_http_date(v).ok()?;
    Some(t.duration_since(std::time::SystemTime::now()).map(|d| d.as_secs()).unwrap_or(0))
}

/// `bytes 0-99/1234` → (0, 99, Some(1234)); total may be `*`.
fn parse_content_range(v: &str) -> Option<(u64, u64, Option<u64>)> {
    let v = v.trim().strip_prefix("bytes")?.trim();
    let (range, total) = v.split_once('/')?;
    let (s, e) = range.split_once('-')?;
    Some((s.trim().parse().ok()?, e.trim().parse().ok()?, total.trim().parse().ok()))
}

fn name_from_url(u: &Url) -> String {
    let seg = u.path_segments().and_then(|mut s| s.next_back().map(str::to_string)).unwrap_or_default();
    let dec = percent_encoding::percent_decode_str(&seg).decode_utf8_lossy().into_owned();
    safe_name(&dec)
}

fn name_from_disposition(v: &str) -> Option<String> {
    // RFC 6266: prefer filename*=UTF-8''..., then filename="...".
    for part in v.split(';').map(str::trim) {
        if let Some(rest) = part.strip_prefix("filename*=").or_else(|| part.strip_prefix("FILENAME*=")) {
            let rest = rest.trim_matches('"');
            if let Some((_, enc)) = rest.split_once("''") {
                let d = percent_encoding::percent_decode_str(enc).decode_utf8_lossy().into_owned();
                if !d.is_empty() {
                    return Some(d);
                }
            }
        }
    }
    for part in v.split(';').map(str::trim) {
        let lower = part.to_ascii_lowercase();
        if lower.starts_with("filename=") {
            let d = part[9..].trim().trim_matches('"').to_string();
            if !d.is_empty() {
                return Some(d);
            }
        }
    }
    None
}

/// SEC-4: a server-supplied name becomes exactly one harmless path component.
pub fn safe_name(name: &str) -> String {
    let last = name.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = last.chars().filter(|c| !c.is_control()).collect();
    // In one pass, so that cleaning a cleaned name changes nothing (". .:" used to need two).
    let cleaned = cleaned.trim_matches(|c: char| c == '.' || c.is_whitespace()).to_string();
    // Shortening can uncover a device name ("CON <long>.txt"), hence the second pass.
    let cleaned = NameRules::Windows.encode(&shorten(NameRules::Windows.encode(&cleaned)));
    if cleaned.is_empty() || check_untrusted_name(&cleaned).is_err() { "download".into() } else { cleaned }
}

/// The longest name a download is given, in bytes. File systems stop at 255
/// bytes or UTF-16 units, and the temporary file needs room for its suffix.
const MAX_NAME_BYTES: usize = 200;

/// Cut an over-long name, keeping a short extension.
fn shorten(name: String) -> String {
    if name.len() <= MAX_NAME_BYTES {
        return name;
    }
    let ext = match name.rfind('.') {
        Some(i) if i > 0 && name.len() - i <= 16 => &name[i..],
        _ => "",
    };
    // Four bytes are kept back for the marker a device name gets.
    let mut cut = MAX_NAME_BYTES - 4 - ext.len();
    while !name.is_char_boundary(cut) {
        cut -= 1;
    }
    let stem = name[..cut].trim_end_matches(['.', ' ']);
    if ext.is_empty() {
        // The cut may have left a dot or a space at the end; the stem has none.
        return stem.to_string();
    }
    format!("{stem}{ext}")
}

fn base64(input: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for c in input.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if c.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if c.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_range() {
        assert_eq!(parse_content_range("bytes 0-99/1234"), Some((0, 99, Some(1234))));
        assert_eq!(parse_content_range("bytes 5-9/*"), Some((5, 9, None)));
        assert_eq!(parse_content_range("items 0-1/2"), None);
    }
    #[test]
    fn names_are_made_safe() {
        assert_eq!(safe_name("../../etc/passwd"), "passwd");
        assert_eq!(safe_name("..\\..\\evil.exe"), "evil.exe");
        assert_eq!(safe_name(""), "download");
        assert_eq!(safe_name(".."), "download");
        assert!(!safe_name("a:b?.txt").contains([':', '?']));
        assert_eq!(safe_name("CON"), NameRules::Windows.encode("CON"));
        assert_eq!(name_from_disposition("attachment; filename=\"a b.zip\"").unwrap(), "a b.zip");
        assert_eq!(
            name_from_disposition("attachment; filename*=UTF-8''na%C3%AFve.txt; filename=x.txt").unwrap(),
            "naïve.txt"
        );
    }
    #[test]
    fn redaction() {
        let r = redact_url("https://user:pw@h.example/p/file.bin?X-Amz-Signature=abc&x=1#frag");
        assert!(!r.contains("abc") && !r.contains("pw") && !r.contains("user"), "{r}");
        assert!(r.starts_with("https://h.example/p/file.bin"));
    }
    #[test]
    fn b64() {
        assert_eq!(base64(b"user:pass"), "dXNlcjpwYXNz");
        assert_eq!(base64(b"a"), "YQ==");
        assert_eq!(base64(b"ab"), "YWI=");
    }
}

/// Fuzz-style tests of everything here that parses what a server sent (spec §12.2).
#[cfg(test)]
#[path = "http_fuzz.rs"]
mod fuzz;
