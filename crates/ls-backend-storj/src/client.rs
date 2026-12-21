//! Client side of the `lsync-storj` helper protocol.
//!
//! Frames, identical in both directions:
//!
//! ```text
//! u32 BE header length | JSON header | u32 BE payload length | payload
//! ```
//!
//! Every request carries an `id`; every frame the helper sends back carries
//! the same `id`, so any number of operations share one helper process.
//!
//! | Client sends | Helper answers |
//! |---|---|
//! | `hello` (first; carries the access grant) | `ok` / `err` |
//! | any unary op | `ok` / `err` |
//! | `download`, `list` | `data`* then `end` / `err`; the client sends `ack` per `data` |
//! | `upload_part`, then `part_data`*, `part_end` | `ack` per `part_data`, then `ok` / `err` |
//! | `cancel` (id of a running call) | nothing more for that id is delivered |
//!
//! Flow control: at most [`WINDOW`] unacknowledged frames per stream in either
//! direction, so a slow consumer bounds memory on both sides without stalling
//! other calls on the pipe.
//!
//! The helper's stderr carries log lines only. The helper exits when its
//! stdin closes; it is also killed when the connection is dropped.

use bytes::Bytes;
use ls_vfs::{Error, ErrorKind};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, BufWriter};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

/// Protocol version this client speaks.
const PROTO: u64 = 1;
/// Unacknowledged frames allowed per stream (must match the helper).
pub(crate) const WINDOW: usize = 16;
/// Size of one `part_data` frame.
const UPLOAD_CHUNK: usize = 256 * 1024;
const MAX_HEADER: usize = 4 << 20;
const MAX_PAYLOAD: usize = 8 << 20;
const HELLO_TIMEOUT: Duration = Duration::from_secs(30);

/// Raw kind used when the helper process went away.
pub(crate) const DIED: &str = "helper_died";

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// An error from the helper, keeping the protocol's finer-grained kind.
#[derive(Debug, Clone)]
pub(crate) struct CallError {
    pub raw: String,
    pub err: Error,
}

impl CallError {
    pub fn new(raw: &str, msg: impl Into<String>) -> Self {
        Self { raw: raw.to_string(), err: Error::new(kind_from_raw(raw), msg) }
    }
    pub fn is(&self, raw: &str) -> bool {
        self.raw == raw
    }
    fn protocol(msg: impl std::fmt::Display) -> Self {
        Self::new("other", format!("storj helper protocol error: {msg}"))
    }
}

impl From<CallError> for Error {
    fn from(e: CallError) -> Self {
        e.err
    }
}

fn kind_from_raw(raw: &str) -> ErrorKind {
    match raw {
        "not_found" | "bucket_not_found" => ErrorKind::NotFound,
        "already_exists" => ErrorKind::AlreadyExists,
        "permission_denied" => ErrorKind::PermissionDenied,
        "auth" => ErrorKind::Auth,
        "transient" | DIED => ErrorKind::Transient,
        "throttled" => ErrorKind::Throttled,
        "unsupported" => ErrorKind::Unsupported,
        "invalid_path" => ErrorKind::InvalidPath,
        "cancelled" => ErrorKind::Cancelled,
        "locked" => ErrorKind::Locked,
        "no_space" => ErrorKind::NoSpace,
        "changed" => ErrorKind::Changed,
        // "not_empty", "upload_gone", "other" and anything newer.
        _ => ErrorKind::Other,
    }
}

/// How to start the helper. `access` is a secret: it is only ever written to
/// the helper's stdin.
pub(crate) struct Spec {
    pub path: PathBuf,
    pub fake: bool,
    pub access: String,
    pub fake_min_part: u64,
    pub fake_read_delay_ms: u64,
}

impl Spec {
    /// Remove the access grant from text that may reach logs or the UI.
    fn scrub(&self, s: &str) -> String {
        if self.access.len() >= 8 && s.contains(&self.access) {
            s.replace(&self.access, "[access grant]")
        } else {
            s.to_string()
        }
    }
    /// Arguments passed to the helper. Never contains the access grant.
    pub fn args(&self) -> Vec<&'static str> {
        if self.fake { vec!["--fake"] } else { vec![] }
    }
}

/// What the helper reported about the access at start-up (nothing secret).
#[derive(Debug, Clone)]
pub(crate) struct Hello {
    pub satellite: String,
    pub access_id: String,
}

struct Frame {
    header: Vec<u8>,
    payload: Bytes,
}

enum Raw {
    Data(Value, Bytes),
    Ack,
    Done(Value),
    Failed(CallError),
}

/// One event of a call, as seen by its owner.
pub(crate) enum Event {
    Data(Value, Bytes),
    Ack,
    Done(Value),
}

struct Pending {
    dead: bool,
    map: HashMap<u64, mpsc::UnboundedSender<Raw>>,
}

struct Shared {
    pending: Mutex<Pending>,
    last_log: Mutex<String>,
}

/// One running helper process.
pub(crate) struct Conn {
    out: mpsc::UnboundedSender<Frame>,
    shared: Arc<Shared>,
    next_id: AtomicU64,
    child: Mutex<Child>,
    pid: Option<u32>,
    tasks: Vec<JoinHandle<()>>,
}

impl Drop for Conn {
    fn drop(&mut self) {
        // Stopping the writer closes the helper's stdin (it exits on EOF);
        // the kill is the backstop.
        for t in &self.tasks {
            t.abort();
        }
        let _ = lock(&self.child).start_kill();
    }
}

impl Conn {
    fn is_dead(&self) -> bool {
        lock(&self.shared.pending).dead
    }

    fn died(&self) -> CallError {
        let log = lock(&self.shared.last_log).clone();
        let mut msg = "the Storj helper process exited unexpectedly".to_string();
        if !log.is_empty() {
            msg.push_str(": ");
            msg.push_str(&log);
        }
        CallError::new(DIED, msg)
    }

    fn send(&self, mut header: Map<String, Value>, id: u64, payload: Bytes) -> Result<(), CallError> {
        header.insert("id".into(), json!(id));
        let header = serde_json::to_vec(&Value::Object(header)).map_err(CallError::protocol)?;
        self.out.send(Frame { header, payload }).map_err(|_| self.died())
    }

    fn notify(&self, op: &str, id: u64) {
        let mut h = Map::new();
        h.insert("op".into(), json!(op));
        let _ = self.send(h, id, Bytes::new());
    }

    /// Send a request and register for its responses.
    fn start(self: &Arc<Self>, header: Map<String, Value>, payload: Bytes) -> Result<Call, CallError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::unbounded_channel();
        {
            let mut p = lock(&self.shared.pending);
            if p.dead {
                drop(p);
                return Err(self.died());
            }
            p.map.insert(id, tx);
        }
        let call = Call { conn: self.clone(), id, rx, finished: false };
        // On failure `call` drops here and unregisters itself.
        self.send(header, id, payload)?;
        Ok(call)
    }
}

/// An in-flight request. Dropping it before it finished cancels the
/// operation inside the helper.
pub(crate) struct Call {
    conn: Arc<Conn>,
    id: u64,
    rx: mpsc::UnboundedReceiver<Raw>,
    finished: bool,
}

impl Call {
    /// Next event. `Event::Done` and errors are final.
    pub async fn next(&mut self) -> Result<Event, CallError> {
        if self.finished {
            return Err(CallError::protocol("call polled after it finished"));
        }
        match self.rx.recv().await {
            None => {
                self.finished = true;
                Err(self.conn.died())
            }
            Some(Raw::Data(h, b)) => {
                // Taking a frame frees one slot of the helper's send window.
                self.conn.notify("ack", self.id);
                Ok(Event::Data(h, b))
            }
            Some(Raw::Ack) => Ok(Event::Ack),
            Some(Raw::Done(h)) => {
                self.finished = true;
                Ok(Event::Done(h))
            }
            Some(Raw::Failed(e)) => {
                self.finished = true;
                Err(e)
            }
        }
    }

    /// Wait for the final response, ignoring anything else.
    pub async fn done(mut self) -> Result<Value, CallError> {
        loop {
            if let Event::Done(v) = self.next().await? {
                return Ok(v);
            }
        }
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        if !self.finished {
            lock(&self.conn.shared.pending).map.remove(&self.id);
            self.conn.notify("cancel", self.id);
        }
    }
}

async fn write_loop(stdin: ChildStdin, mut rx: mpsc::UnboundedReceiver<Frame>) {
    let mut w = BufWriter::with_capacity(64 * 1024, stdin);
    while let Some(f) = rx.recv().await {
        let r = async {
            w.write_all(&(f.header.len() as u32).to_be_bytes()).await?;
            w.write_all(&f.header).await?;
            w.write_all(&(f.payload.len() as u32).to_be_bytes()).await?;
            if !f.payload.is_empty() {
                w.write_all(&f.payload).await?;
            }
            if rx.is_empty() {
                w.flush().await?;
            }
            Ok::<(), std::io::Error>(())
        }
        .await;
        if r.is_err() {
            // The helper is gone; the read loop reports it.
            return;
        }
    }
}

async fn read_frame(r: &mut BufReader<ChildStdout>) -> std::io::Result<(Vec<u8>, Bytes)> {
    let bad = |m: &str| std::io::Error::new(std::io::ErrorKind::InvalidData, m.to_string());
    let hl = r.read_u32().await? as usize;
    if hl == 0 || hl > MAX_HEADER {
        return Err(bad("header length out of range"));
    }
    let mut header = vec![0u8; hl];
    r.read_exact(&mut header).await?;
    let pl = r.read_u32().await? as usize;
    if pl > MAX_PAYLOAD {
        return Err(bad("payload length out of range"));
    }
    let mut payload = vec![0u8; pl];
    r.read_exact(&mut payload).await?;
    Ok((header, Bytes::from(payload)))
}

async fn read_loop(stdout: ChildStdout, shared: Arc<Shared>, spec: Arc<Spec>) {
    let mut r = BufReader::with_capacity(256 * 1024, stdout);
    loop {
        let (header, payload) = match read_frame(&mut r).await {
            Ok(f) => f,
            Err(e) => {
                if e.kind() != std::io::ErrorKind::UnexpectedEof {
                    tracing::warn!(target: "lsync_storj", "reading from storj helper: {e}");
                }
                break;
            }
        };
        let Ok(h) = serde_json::from_slice::<Value>(&header) else {
            tracing::warn!(target: "lsync_storj", "storj helper sent an unreadable header");
            break;
        };
        let (Some(id), Some(t)) = (h.get("id").and_then(Value::as_u64), h.get("t").and_then(Value::as_str)) else {
            tracing::warn!(target: "lsync_storj", "storj helper sent a header without id/t");
            break;
        };
        let (raw, last) = match t {
            "data" => (Raw::Data(h, payload), false),
            "ack" => (Raw::Ack, false),
            "ok" | "end" => (Raw::Done(h), true),
            "err" => {
                let kind = h.get("kind").and_then(Value::as_str).unwrap_or("other");
                let msg = h.get("msg").and_then(Value::as_str).unwrap_or("storj helper reported an error");
                (Raw::Failed(CallError::new(kind, spec.scrub(msg))), true)
            }
            _ => continue,
        };
        let mut p = lock(&shared.pending);
        // Unknown ids are calls the owner already dropped (cancelled).
        if last {
            if let Some(tx) = p.map.remove(&id) {
                let _ = tx.send(raw);
            }
        } else if let Some(tx) = p.map.get(&id)
            && tx.send(raw).is_err()
        {
            p.map.remove(&id);
        }
    }
    let mut p = lock(&shared.pending);
    p.dead = true;
    p.map.clear(); // wakes every waiting call with "helper died"
}

async fn log_loop(stderr: tokio::process::ChildStderr, shared: Arc<Shared>, spec: Arc<Spec>) {
    let mut lines = BufReader::new(stderr).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let line = spec.scrub(line.trim_end());
        if line.is_empty() {
            continue;
        }
        tracing::debug!(target: "lsync_storj", "{line}");
        let mut last = lock(&shared.last_log);
        last.clear();
        last.extend(line.chars().take(300));
    }
}

async fn spawn(spec: &Arc<Spec>) -> Result<(Arc<Conn>, Hello), CallError> {
    let mut cmd = Command::new(&spec.path);
    cmd.args(spec.args()).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let mut child = cmd.spawn().map_err(|e| {
        CallError::new(
            if e.kind() == std::io::ErrorKind::NotFound { "other" } else { "transient" },
            format!("could not start the Storj helper {}: {e}", spec.path.display()),
        )
    })?;
    let (Some(stdin), Some(stdout), Some(stderr)) = (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        return Err(CallError::protocol("helper pipes unavailable"));
    };
    let shared = Arc::new(Shared {
        pending: Mutex::new(Pending { dead: false, map: HashMap::new() }),
        last_log: Mutex::new(String::new()),
    });
    let (out, out_rx) = mpsc::unbounded_channel();
    let pid = child.id();
    let tasks = vec![
        tokio::spawn(write_loop(stdin, out_rx)),
        tokio::spawn(read_loop(stdout, shared.clone(), spec.clone())),
        tokio::spawn(log_loop(stderr, shared.clone(), spec.clone())),
    ];
    let conn = Arc::new(Conn { out, shared, next_id: AtomicU64::new(1), child: Mutex::new(child), pid, tasks });

    // The access grant travels only here: in the first frame on stdin.
    let mut h = Map::new();
    h.insert("op".into(), json!("hello"));
    h.insert("access".into(), json!(spec.access));
    if spec.fake {
        h.insert("fake_min_part".into(), json!(spec.fake_min_part));
        h.insert("fake_read_delay_ms".into(), json!(spec.fake_read_delay_ms));
    }
    let call = conn.start(h, Bytes::new())?;
    let v = match tokio::time::timeout(HELLO_TIMEOUT, call.done()).await {
        Ok(r) => r?,
        Err(_) => return Err(CallError::new("transient", "the Storj helper did not answer in time")),
    };
    if v.get("proto").and_then(Value::as_u64) != Some(PROTO) {
        return Err(CallError::protocol("helper speaks a different protocol version; rebuild lsync-storj"));
    }
    let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
    Ok((conn, Hello { satellite: s("satellite"), access_id: s("access_id") }))
}

/// Owns the helper process and restarts it when it dies.
pub(crate) struct Client {
    spec: Arc<Spec>,
    conn: tokio::sync::Mutex<Option<Arc<Conn>>>,
    pub hello: Hello,
}

impl Client {
    pub async fn connect(spec: Spec) -> Result<Self, CallError> {
        let spec = Arc::new(spec);
        let (conn, hello) = spawn(&spec).await?;
        Ok(Self { spec, conn: tokio::sync::Mutex::new(Some(conn)), hello })
    }

    async fn conn(&self) -> Result<Arc<Conn>, CallError> {
        let mut g = self.conn.lock().await;
        if let Some(c) = g.as_ref() {
            if !c.is_dead() {
                return Ok(c.clone());
            }
            tracing::warn!(target: "lsync_storj", "storj helper exited; restarting it");
        }
        *g = None;
        let (c, _) = spawn(&self.spec).await?;
        *g = Some(c.clone());
        Ok(c)
    }

    fn header(op: &str, args: Value) -> Map<String, Value> {
        let mut h = match args {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        h.insert("op".into(), json!(op));
        h
    }

    /// One request, one response. If the helper turns out to be dead the
    /// request is replayed once on a fresh helper, but only when `idempotent`:
    /// replaying a move or a commit that may already have happened is left
    /// to the caller, which sees a `Transient` error instead.
    pub async fn call(&self, op: &str, args: Value, payload: Bytes, idempotent: bool) -> Result<Value, CallError> {
        let header = Self::header(op, args);
        let mut attempt = 0;
        loop {
            let conn = self.conn().await?;
            let r = match conn.start(header.clone(), payload.clone()) {
                Ok(call) => call.done().await,
                Err(e) => Err(e),
            };
            match r {
                Err(e) if e.is(DIED) && idempotent && attempt == 0 => attempt += 1,
                r => return r,
            }
        }
    }

    /// Start a `download` or `list` stream.
    pub async fn stream(&self, op: &str, args: Value) -> Result<Call, CallError> {
        let header = Self::header(op, args);
        let conn = self.conn().await?;
        match conn.start(header.clone(), Bytes::new()) {
            Err(e) if e.is(DIED) => self.conn().await?.start(header, Bytes::new()),
            r => r,
        }
    }

    /// Upload one part, streaming it in window-limited frames.
    pub async fn upload_part(&self, args: Value, data: Bytes) -> Result<Value, CallError> {
        let mut header = Self::header("upload_part", args);
        header.insert("size".into(), json!(data.len()));
        let mut attempt = 0;
        loop {
            let conn = self.conn().await?;
            match Self::upload_part_on(&conn, header.clone(), &data).await {
                // Parts are replaced when re-sent, so a replay is safe.
                Err(e) if e.is(DIED) && attempt == 0 => attempt += 1,
                r => return r,
            }
        }
    }

    async fn upload_part_on(conn: &Arc<Conn>, header: Map<String, Value>, data: &Bytes) -> Result<Value, CallError> {
        let mut call = conn.start(header, Bytes::new())?;
        let mut credit = WINDOW;
        let mut off = 0;
        while off < data.len() {
            while credit == 0 {
                match call.next().await? {
                    Event::Ack => credit += 1,
                    Event::Done(_) => return Err(CallError::protocol("part finished before its data was sent")),
                    Event::Data(..) => {}
                }
            }
            let end = (off + UPLOAD_CHUNK).min(data.len());
            let mut h = Map::new();
            h.insert("op".into(), json!("part_data"));
            conn.send(h, call.id, data.slice(off..end))?;
            credit -= 1;
            off = end;
        }
        conn.notify("part_end", call.id);
        call.done().await
    }

    /// Stop the helper. The next call starts a new one.
    pub async fn shutdown(&self) {
        *self.conn.lock().await = None;
    }

    pub async fn pid(&self) -> Option<u32> {
        self.conn.lock().await.as_ref().and_then(|c| c.pid)
    }

    pub fn args(&self) -> Vec<&'static str> {
        self.spec.args()
    }

    /// Kill the helper without telling anyone (tests).
    pub async fn kill(&self) {
        if let Some(c) = self.conn.lock().await.as_ref() {
            let _ = lock(&c.child).start_kill();
        }
    }
}
