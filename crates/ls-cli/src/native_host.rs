//! `lsync-native-host`: the browser extension's only way into the app (spec UI-13).
//!
//! One request on stdin, one response on stdout, then exit. Nothing but the
//! framed response is ever written to stdout. See `extension/PROTOCOL.md`.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod ext;

use ls_backends::{HttpBackend, HttpOptions};
use ls_config::{Paths, Settings};
use ls_engine::UrlSource;
use ls_ipc::{Client, Command, Reply};
use ls_vfs::{Backend, META_SIZE_UNKNOWN, VPath};
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::time::{Duration, Instant};

const PROTOCOL: u32 = 1;
/// The extension throws away answers later than 2 s; stay inside that.
const DEADLINE: Duration = Duration::from_millis(1700);
/// For a captured download it waits 4 s, because the link is tried first.
const CAPTURE_DEADLINE: Duration = Duration::from_millis(3500);
const MAX_REQUEST: usize = 4 << 20;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Download {
    url: String,
    #[serde(default)]
    filename: Option<String>,
    #[serde(default)]
    referrer: Option<String>,
    #[serde(default)]
    user_agent: Option<String>,
    #[serde(default)]
    cookies: Option<String>,
    #[serde(default)]
    headers: Vec<(String, String)>,
    /// The browser is downloading this already and stops when we answer `ok`.
    #[serde(default)]
    captured: bool,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    mime: Option<String>,
}

fn error(message: impl Into<String>) -> Value {
    json!({ "type": "error", "message": message.into() })
}

fn read_request() -> Option<Value> {
    read_frame(&mut std::io::stdin().lock())
}

/// One native-messaging frame: a 4-byte length in the machine's byte order,
/// then that many bytes of JSON. Anything else is no request.
fn read_frame(input: &mut impl Read) -> Option<Value> {
    let mut len = [0u8; 4];
    input.read_exact(&mut len).ok()?;
    let len = u32::from_ne_bytes(len) as usize;
    if len == 0 || len > MAX_REQUEST {
        return None;
    }
    let mut buf = vec![0u8; len];
    input.read_exact(&mut buf).ok()?;
    serde_json::from_slice(&buf).ok()
}

fn write_response(v: &Value) {
    let body = v.to_string().into_bytes();
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(&(body.len() as u32).to_ne_bytes());
    let _ = out.write_all(&body);
    let _ = out.flush();
}

fn start_app() -> bool {
    let Some(app) = ext::sibling("lumiere-sync") else { return false };
    let mut cmd = std::process::Command::new(app);
    cmd.arg("--background")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use std::os::windows::process::CommandExt;
        // The app must not inherit our pipes: the browser waits for them to close.
        unsafe extern "system" {
            fn SetHandleInformation(handle: *mut std::ffi::c_void, mask: u32, flags: u32) -> i32;
        }
        const HANDLE_FLAG_INHERIT: u32 = 1;
        for h in
            [std::io::stdin().as_raw_handle(), std::io::stdout().as_raw_handle(), std::io::stderr().as_raw_handle()]
        {
            if !h.is_null() {
                // SAFETY: a handle of this process, valid for its whole life; the call only clears a flag.
                unsafe { SetHandleInformation(h.cast(), HANDLE_FLAG_INHERIT, 0) };
            }
        }
        // Detached and outside the browser's job, so it outlives this host.
        const DETACHED: u32 = 0x0000_0008 | 0x0000_0200;
        const BREAKAWAY: u32 = 0x0100_0000;
        if cmd.creation_flags(DETACHED | BREAKAWAY).spawn().is_ok() {
            return true;
        }
        cmd.creation_flags(DETACHED);
    }
    cmd.spawn().is_ok()
}

/// The running app, starting it if needed, within what is left of the deadline.
async fn app(paths: &Paths, started: Instant, deadline: Duration) -> Option<Client> {
    if let Ok(Some(c)) = Client::connect(paths).await {
        return Some(c);
    }
    if !start_app() {
        return None;
    }
    while started.elapsed() + Duration::from_millis(250) < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if let Ok(Some(c)) = Client::connect(paths).await {
            return Some(c);
        }
    }
    None
}

fn http_url(s: &str) -> bool {
    let l = s.trim_start().to_ascii_lowercase();
    l.starts_with("http://") || l.starts_with("https://")
}

/// Headers the extension must never set through `headers`, plus ones that would break the request.
fn header_allowed(name: &str) -> bool {
    let n = name.trim().to_ascii_lowercase();
    !n.is_empty()
        && n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && !matches!(
            n.as_str(),
            "cookie"
                | "referer"
                | "user-agent"
                | "host"
                | "content-length"
                | "transfer-encoding"
                | "connection"
                | "range"
        )
}

/// What the extension asked for, reduced to what may be passed on.
/// `None`: not an http or https link.
fn url_source(d: Download) -> Option<UrlSource> {
    if !http_url(&d.url) {
        return None;
    }
    let clean =
        |s: Option<String>| s.map(|v| v.trim().to_string()).filter(|v| !v.is_empty() && !v.contains(['\r', '\n']));
    Some(UrlSource {
        url: d.url.trim().to_string(),
        headers: d.headers.into_iter().filter(|(k, v)| header_allowed(k) && !v.contains(['\r', '\n'])).collect(),
        cookies: clean(d.cookies),
        referer: clean(d.referrer).filter(|r| http_url(r)),
        user_agent: clean(d.user_agent),
        // SEC-4: the engine validates the name again and never treats it as a path.
        file_name: clean(d.filename),
        ..Default::default()
    })
}

/// UI-14: can the app get the file the browser is getting? The browser's copy
/// is cancelled once we accept, and a form result, a link that works once or a
/// page behind a login would then be gone.
async fn same_file(url: &UrlSource, size: Option<u64>, mime: Option<&str>) -> bool {
    let opts = HttpOptions {
        headers: url.headers.clone(),
        cookies: url.cookies.clone(),
        referer: url.referer.clone(),
        user_agent: url.user_agent.clone(),
        ..Default::default()
    };
    let Ok(b) = HttpBackend::new(&url.url, opts) else { return false };
    let Ok(e) = b.stat(&VPath::root()).await else { return false };
    let is_page = |m: Option<&str>| m.is_some_and(|m| m.trim_start().to_ascii_lowercase().starts_with("text/html"));
    if is_page(e.content_type.as_deref()) && !is_page(mime) {
        return false;
    }
    // A playlist has the size of the video here, and of the list in the browser.
    let playlist = e.content_type.as_deref().is_some_and(|t| matches!(t, "video/mp2t" | "video/mp4"))
        && url.url.to_ascii_lowercase().contains(".m3u8");
    match size {
        Some(n) if !playlist && !e.metadata.contains_key(META_SIZE_UNKNOWN) => e.size == n,
        _ => true,
    }
}

async fn download(paths: &Paths, d: Download, started: Instant) -> Value {
    let (captured, size, mime) = (d.captured, d.size, d.mime.clone());
    let Some(url) = url_source(d) else {
        return error("Only http and https links can be downloaded.");
    };
    let deadline = if captured { CAPTURE_DEADLINE } else { DEADLINE };
    // Both take time and neither needs the other.
    let (client, same) = tokio::join!(app(paths, started, deadline), async {
        !captured || same_file(&url, size, mime.as_deref()).await
    });
    if !same {
        return error("The server did not give Lumiere Sync the same file, so the browser keeps the download.");
    }
    let Some(client) = client else {
        return error("Lumiere Sync is not running and could not be started.");
    };
    // `ok` promises the job is in the journal; the app answers only after writing it.
    match client.call(Command::AddDownload { url: Box::new(url), dir: None }).await {
        Ok(Reply::Id { id }) => json!({ "type": "ok", "id": id }),
        Ok(_) => error("Lumiere Sync gave an unexpected answer."),
        Err(e) => error(e.message),
    }
}

fn config(paths: &Paths) -> Value {
    let s = Settings::load(paths).unwrap_or_default();
    json!({
        "type": "config",
        "capture": {
            // Capture is switched on in the browser, where the permission is granted.
            "enabled": false,
            "extensions": s.downloads.capture_extensions,
            "minSizeKib": s.downloads.capture_min_size_kib,
            "excludedSites": s.downloads.capture_excluded_sites,
        }
    })
}

async fn handle(paths: &Paths, req: Value, started: Instant) -> Value {
    match req.get("type").and_then(Value::as_str) {
        Some("ping") => json!({ "type": "pong", "version": env!("CARGO_PKG_VERSION"), "protocol": PROTOCOL }),
        Some("config") => config(paths),
        Some("download") => match serde_json::from_value::<Download>(req) {
            Ok(d) => download(paths, d, started).await,
            Err(_) => error("The download request was not understood."),
        },
        _ => error("Lumiere Sync does not understand this request. Update the app or the extension."),
    }
}

fn main() {
    let started = Instant::now();
    let args: Vec<String> = std::env::args().skip(1).collect();
    // PKG-12: only our own extensions; anyone else gets no answer at all.
    if !ext::ids().caller_allowed(&args) {
        std::process::exit(1);
    }
    let Some(req) = read_request() else { std::process::exit(1) };
    let paths = Paths::discover();
    let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else { std::process::exit(1) };
    let captured = req.get("captured").and_then(Value::as_bool).unwrap_or(false);
    let deadline = if captured { CAPTURE_DEADLINE } else { DEADLINE };
    let answer = rt.block_on(async {
        // A late answer is discarded by the extension and the browser keeps the download,
        // so a job must not be queued after the deadline: give up instead.
        match tokio::time::timeout(deadline.saturating_sub(started.elapsed()), handle(&paths, req, started)).await {
            Ok(v) => v,
            Err(_) => error("Lumiere Sync did not answer in time."),
        }
    });
    write_response(&answer);
    rt.shutdown_background();
    std::process::exit(0);
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, http::StatusCode, http::header::CONTENT_TYPE, response::IntoResponse, routing::get};

    /// UI-14: only a link that gives the app what it gave the browser is taken over.
    #[tokio::test]
    async fn a_captured_download_is_tried_before_it_is_accepted() {
        let zip = || async { ([(CONTENT_TYPE, "application/zip")], vec![7u8; 5000]) };
        let page = || async { ([(CONTENT_TYPE, "text/html; charset=utf-8")], "<p>Sign in") };
        let used = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let once = move || async move {
            if used.swap(true, std::sync::atomic::Ordering::SeqCst) {
                return StatusCode::GONE.into_response();
            }
            vec![7u8; 5000].into_response()
        };
        let app = Router::new()
            .route("/a.zip", get(zip))
            .route("/login", get(page))
            .route("/form", axum::routing::post(zip))
            .route("/once", get(once))
            .route("/slow", get(|| async { tokio::time::sleep(Duration::from_secs(60)).await }));
        let lis = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", lis.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(lis, app).await });
        let src = |p: &str| UrlSource { url: format!("{base}{p}"), ..Default::default() };
        let zip = Some("application/zip");
        assert!(same_file(&src("/a.zip"), Some(5000), zip).await);
        assert!(same_file(&src("/a.zip"), None, None).await, "the browser does not always know");
        assert!(!same_file(&src("/a.zip"), Some(5001), zip).await, "another size");
        assert!(!same_file(&src("/login"), None, zip).await, "a page instead of the file");
        assert!(same_file(&src("/login"), None, Some("text/html")).await, "a page was wanted");
        assert!(!same_file(&src("/form"), Some(5000), zip).await, "the result of a form");
        assert!(!same_file(&src("/once"), Some(5000), zip).await, "a link the browser has used up");
        // No answer in time is no `ok`: main() gives up at the deadline.
        assert!(tokio::time::timeout(Duration::from_millis(300), same_file(&src("/slow"), None, zip)).await.is_err());
    }
}

/// Fuzz-style tests of what the browser extension can send (spec §12.2).
#[cfg(test)]
#[path = "native_host_fuzz.rs"]
mod fuzz;
