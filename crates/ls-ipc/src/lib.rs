//! One process owns the journal (ARCH-5). Every other launch (a second
//! window, the CLI, the browser's native-messaging host) forwards its request
//! to the owner over a local socket (Unix) or named pipe (Windows).
//!
//! Access is limited to the current user: a client must present a random
//! token that the owner writes into the per-user state folder.
//!
//! Wire format: one JSON document per line.
//! client → owner: `{"hello":"<token>"}` then `{"id":N,"cmd":{"pause":{"id":3}}}`
//! owner → client: `{"id":N,"ok":{...}}`, `{"id":N,"err":{"kind":..,"message":..}}`, `{"event":{...}}`

use fs4::fs_std::FileExt;
use interprocess::local_socket::tokio::{Stream, prelude::*};
use interprocess::local_socket::{GenericFilePath, GenericNamespaced, ListenerOptions, Name, ToFsName, ToNsName};
use ls_config::{Paths, Settings};
use ls_engine::*;
use ls_vfs::{Error, ErrorKind, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

pub const PROTOCOL: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Command {
    Ping,
    Submit {
        spec: Box<JobSpec>,
    },
    Jobs,
    Job {
        id: JobId,
    },
    Items {
        job: JobId,
        offset: u64,
        limit: u64,
    },
    FailedItems {
        job: JobId,
        limit: u64,
    },
    Pause {
        id: JobId,
    },
    Resume {
        id: JobId,
    },
    Cancel {
        id: JobId,
    },
    Retry {
        id: JobId,
    },
    Remove {
        id: JobId,
    },
    RollBack {
        id: JobId,
    },
    ClearFinished,
    Reorder {
        id: JobId,
        before: Option<JobId>,
    },
    SetJobLimit {
        id: JobId,
        bps: u64,
    },
    RenewLink {
        id: JobId,
        url: Box<UrlSource>,
    },
    Questions,
    Answer {
        question: u64,
        answer: Answer,
    },
    /// A download handed over by the browser extension or `lsync get`.
    /// `dir` = None: the configured folder for that kind of file (UI-11).
    AddDownload {
        url: Box<UrlSource>,
        dir: Option<String>,
    },
    /// The configuration files changed; reload them (UI-22).
    SettingsChanged,
    /// Bring the window to the front.
    Show,
    /// Start sending events on this connection.
    Subscribe,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Reply {
    Ok,
    Pong { version: String, protocol: u32, pid: u32, gui: bool },
    Id { id: JobId },
    Jobs { jobs: Vec<JobView> },
    Job { job: Option<Box<JobView>> },
    Items { items: Vec<ItemView> },
    Questions { questions: Vec<Question> },
    Count { n: usize },
}

/// What the owning process does for commands the engine cannot answer.
pub trait Host: Send + Sync + 'static {
    fn is_gui(&self) -> bool {
        false
    }
    fn show(&self) {}
    fn settings_changed(&self) {}
}

pub struct Headless;
impl Host for Headless {}

fn url_file_name(u: &UrlSource) -> String {
    if let Some(n) = u.file_name.as_deref().filter(|n| !n.trim().is_empty()) {
        return ls_backends::http::safe_name(n);
    }
    let path = u.url.split(['?', '#']).next().unwrap_or("");
    let last = path.rsplit('/').next().unwrap_or("");
    if last.is_empty() || path.matches('/').count() < 3 {
        return "download".into();
    }
    ls_backends::http::safe_name(last)
}

/// Build the job for a download request.
pub fn download_spec(paths: &Paths, url: UrlSource, dir: Option<String>) -> Result<JobSpec> {
    let lower = url.url.to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return Err(Error::new(ErrorKind::Unsupported, "only http and https links can be downloaded"));
    }
    let settings = Settings::load(paths).unwrap_or_default();
    let folder = match dir.filter(|d| !d.trim().is_empty()) {
        Some(d) => std::path::PathBuf::from(d),
        None => settings.downloads.dir_for(&url_file_name(&url)),
    };
    let into = Location::local(ls_backends::LocalBackend::vpath_for(&folder)?);
    // Nobody is there to answer a question about an existing file: keep both.
    Ok(JobSpec::download(url, into).with(|o| o.conflict = ConflictPolicy::Rename))
}

/// Run one command against the engine.
pub async fn dispatch(engine: &Engine, paths: &Paths, host: &dyn Host, cmd: Command) -> Result<Reply> {
    Ok(match cmd {
        Command::Ping => Reply::Pong {
            version: env!("CARGO_PKG_VERSION").to_string(),
            protocol: PROTOCOL,
            pid: std::process::id(),
            gui: host.is_gui(),
        },
        Command::Submit { spec } => Reply::Id { id: engine.submit(*spec).await? },
        Command::Jobs => Reply::Jobs { jobs: engine.jobs()? },
        Command::Job { id } => Reply::Job { job: engine.job(id)?.map(Box::new) },
        Command::Items { job, offset, limit } => Reply::Items { items: engine.items(job, offset, limit.min(10_000))? },
        Command::FailedItems { job, limit } => Reply::Items { items: engine.failed_items(job, limit.min(10_000))? },
        Command::Pause { id } => engine.pause(id).map(|_| Reply::Ok)?,
        Command::Resume { id } => engine.resume(id).map(|_| Reply::Ok)?,
        Command::Cancel { id } => engine.cancel(id).map(|_| Reply::Ok)?,
        Command::Retry { id } => engine.retry(id).map(|_| Reply::Ok)?,
        Command::Remove { id } => engine.remove(id).map(|_| Reply::Ok)?,
        Command::RollBack { id } => engine.roll_back(id).map(|_| Reply::Ok)?,
        Command::ClearFinished => Reply::Count { n: engine.clear_finished()? },
        Command::Reorder { id, before } => engine.reorder(id, before).map(|_| Reply::Ok)?,
        Command::SetJobLimit { id, bps } => engine.set_job_limit(id, bps).map(|_| Reply::Ok)?,
        Command::RenewLink { id, url } => engine.renew_link(id, *url).await.map(|_| Reply::Ok)?,
        Command::Questions => Reply::Questions { questions: engine.pending_questions() },
        Command::Answer { question, answer } => engine.answer(question, answer).map(|_| Reply::Ok)?,
        Command::AddDownload { url, dir } => {
            let id = engine.submit(download_spec(paths, *url, dir)?).await?;
            host.show();
            Reply::Id { id }
        }
        Command::SettingsChanged => {
            host.settings_changed();
            Reply::Ok
        }
        Command::Show => {
            host.show();
            Reply::Ok
        }
        Command::Subscribe => Reply::Ok,
    })
}

#[derive(Serialize, Deserialize)]
struct WireErr {
    kind: ErrorKind,
    message: String,
}

#[derive(Serialize, Deserialize)]
struct Request {
    id: u64,
    cmd: Command,
}

#[derive(Serialize, Deserialize, Default)]
struct Response {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ok: Option<Reply>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    err: Option<WireErr>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    event: Option<Event>,
}

fn socket_name(paths: &Paths) -> std::io::Result<Name<'static>> {
    if cfg!(windows) {
        paths.ipc_name().to_ns_name::<GenericNamespaced>()
    } else {
        paths.state_dir.join("ipc.sock").to_fs_name::<GenericFilePath>()
    }
}

fn token_file(paths: &Paths) -> std::path::PathBuf {
    paths.state_dir.join("ipc.token")
}

fn io_err(what: &str, e: std::io::Error) -> Error {
    Error::other(format!("{what}: {e}"))
}

/// Held by the process that owns the journal. Dropping it stops the listener.
pub struct Owner {
    _lock: std::fs::File,
    task: tokio::task::JoinHandle<()>,
    clients: Arc<AtomicUsize>,
    paths: Paths,
}

impl Owner {
    /// Try to become the owner. `Ok(None)` means another process already is.
    pub fn claim(paths: &Paths) -> Result<Option<OwnerClaim>> {
        std::fs::create_dir_all(&paths.state_dir).map_err(|e| io_err("cannot create the state folder", e))?;
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(paths.state_dir.join("instance.lock"))
            .map_err(|e| io_err("cannot open the instance lock", e))?;
        match lock.try_lock_exclusive() {
            Ok(true) => Ok(Some(OwnerClaim { lock, paths: paths.clone() })),
            Ok(false) => Ok(None),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
            Err(e) => Err(io_err("cannot lock the instance file", e)),
        }
    }

    /// Clients connected right now.
    pub fn clients(&self) -> usize {
        self.clients.load(Ordering::Relaxed)
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        self.task.abort();
        let _ = std::fs::remove_file(token_file(&self.paths));
        if !cfg!(windows) {
            let _ = std::fs::remove_file(self.paths.state_dir.join("ipc.sock"));
        }
    }
}

/// The instance lock is ours; the engine can be opened and then served.
pub struct OwnerClaim {
    lock: std::fs::File,
    paths: Paths,
}

impl OwnerClaim {
    /// Start answering other processes.
    pub fn serve(self, engine: Engine, host: Arc<dyn Host>) -> Result<Owner> {
        let token = format!("{:032x}", rand::random::<u128>());
        if !cfg!(windows) {
            let _ = std::fs::remove_file(self.paths.state_dir.join("ipc.sock"));
        }
        let listener = ListenerOptions::new()
            .name(socket_name(&self.paths).map_err(|e| io_err("bad socket name", e))?)
            .create_tokio()
            .map_err(|e| io_err("cannot listen for other instances", e))?;
        write_private(&token_file(&self.paths), token.as_bytes())?;
        let clients = Arc::new(AtomicUsize::new(0));
        let (paths, clients2) = (self.paths.clone(), clients.clone());
        let task = tokio::spawn(async move {
            loop {
                let Ok(conn) = listener.accept().await else {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                };
                let (engine, host, token, paths, clients) =
                    (engine.clone(), host.clone(), token.clone(), paths.clone(), clients2.clone());
                tokio::spawn(async move {
                    clients.fetch_add(1, Ordering::Relaxed);
                    let _ = serve_client(conn, engine, host, token, paths).await;
                    clients.fetch_sub(1, Ordering::Relaxed);
                });
            }
        });
        Ok(Owner { _lock: self.lock, task, clients, paths: self.paths })
    }
}

fn write_private(path: &std::path::Path, data: &[u8]) -> Result<()> {
    let mut o = std::fs::OpenOptions::new();
    o.create(true).truncate(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    use std::io::Write;
    let mut f = o.open(path).map_err(|e| io_err("cannot write the instance token", e))?;
    f.write_all(data).map_err(|e| io_err("cannot write the instance token", e))
}

/// The longest first line a client may send. A real one is under 50 bytes;
/// whoever has not shown the token yet does not get to fill our memory.
const MAX_HELLO: u64 = 4096;

/// The first line of a connection, if it is complete, short and text.
async fn read_hello<R: tokio::io::AsyncBufRead + Unpin>(recv: &mut R) -> Option<String> {
    use tokio::io::AsyncReadExt;
    let mut line = Vec::new();
    recv.take(MAX_HELLO).read_until(b'\n', &mut line).await.ok()?;
    if line.pop() != Some(b'\n') {
        return None;
    }
    String::from_utf8(line).ok()
}

/// The longest request line taken after the hello. A job with very many
/// sources is a few megabytes; nothing legitimate comes near this.
pub const MAX_REQUEST_BYTES: usize = 16 << 20;

/// What came in as the next line.
enum Line {
    Text(String),
    /// Longer than the limit; it was read and thrown away up to its end.
    TooLong,
    End,
}

/// Read one line without ever holding more than `max` bytes of it.
async fn read_line_bounded<R: tokio::io::AsyncBufRead + Unpin>(recv: &mut R, max: usize) -> std::io::Result<Line> {
    use tokio::io::AsyncReadExt;
    let mut line = Vec::new();
    let n = (&mut *recv).take(max as u64 + 1).read_until(b'\n', &mut line).await?;
    if n == 0 {
        return Ok(Line::End);
    }
    if line.last() != Some(&b'\n') && line.len() > max {
        // Skip the rest of the line in pieces.
        loop {
            line.clear();
            let n = (&mut *recv).take(64 * 1024).read_until(b'\n', &mut line).await?;
            if n == 0 {
                return Ok(Line::End);
            }
            if line.last() == Some(&b'\n') {
                return Ok(Line::TooLong);
            }
        }
    }
    if line.last() == Some(&b'\n') {
        line.pop();
    }
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    String::from_utf8(line)
        .map(Line::Text)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "the request is not text"))
}

/// Compare the presented token with ours in time that does not depend on
/// where they first differ.
fn same_token(given: &str, ours: &str) -> bool {
    let (a, b) = (given.as_bytes(), ours.as_bytes());
    let mut diff = a.len() ^ b.len();
    for (i, ours) in b.iter().enumerate() {
        // Every byte of ours is looked at, whatever was given.
        let x = a.get(i).copied().unwrap_or(0);
        diff |= usize::from(std::hint::black_box(x ^ ours));
    }
    std::hint::black_box(diff) == 0
}

async fn serve_client(
    conn: Stream,
    engine: Engine,
    host: Arc<dyn Host>,
    token: String,
    paths: Paths,
) -> std::io::Result<()> {
    #[allow(deprecated)] // the suggested `Arc` form gives the same halves; revisit with the next interprocess release
    let (recv, mut send) = conn.split();
    let mut recv = BufReader::new(recv);
    // The first line must prove the client can read this user's state folder.
    #[derive(Deserialize)]
    struct Hello {
        hello: String,
    }
    let first = tokio::time::timeout(Duration::from_secs(5), read_hello(&mut recv)).await;
    let ok =
        matches!(&first, Ok(Some(l)) if serde_json::from_str::<Hello>(l).is_ok_and(|h| same_token(&h.hello, &token)));
    if !ok {
        return Ok(());
    }
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    let writer = tokio::spawn(async move {
        while let Some(mut line) = rx.recv().await {
            line.push('\n');
            if send.write_all(line.as_bytes()).await.is_err() {
                break;
            }
        }
    });
    let mut events: Option<tokio::task::JoinHandle<()>> = None;
    loop {
        let line = match read_line_bounded(&mut recv, MAX_REQUEST_BYTES).await? {
            Line::Text(l) => l,
            Line::End => break,
            Line::TooLong => {
                let r = Response {
                    err: Some(WireErr {
                        kind: ErrorKind::Other,
                        message: format!("bad request: longer than {} MiB", MAX_REQUEST_BYTES >> 20),
                    }),
                    ..Default::default()
                };
                let _ = tx.send(serde_json::to_string(&r).unwrap_or_default());
                continue;
            }
        };
        if line.trim().is_empty() {
            continue;
        }
        let req: Request = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                let r = Response {
                    err: Some(WireErr { kind: ErrorKind::Other, message: format!("bad request: {e}") }),
                    ..Default::default()
                };
                let _ = tx.send(serde_json::to_string(&r).unwrap_or_default());
                continue;
            }
        };
        if matches!(req.cmd, Command::Subscribe) && events.is_none() {
            let mut sub = engine.subscribe();
            let tx2 = tx.clone();
            events = Some(tokio::spawn(async move {
                loop {
                    match sub.recv().await {
                        Ok(e) => {
                            let r = Response { event: Some(e), ..Default::default() };
                            if tx2.send(serde_json::to_string(&r).unwrap_or_default()).is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(_) => break,
                    }
                }
            }));
        }
        let resp = match dispatch(&engine, &paths, host.as_ref(), req.cmd).await {
            Ok(r) => Response { id: Some(req.id), ok: Some(r), ..Default::default() },
            Err(e) => Response {
                id: Some(req.id),
                err: Some(WireErr { kind: e.kind, message: e.message }),
                ..Default::default()
            },
        };
        if tx.send(serde_json::to_string(&resp).unwrap_or_default()).is_err() {
            break;
        }
    }
    if let Some(e) = events {
        e.abort();
    }
    writer.abort();
    Ok(())
}

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Reply>>>>>;

/// A connection to the owning process.
pub struct Client {
    tx: mpsc::UnboundedSender<String>,
    pending: Pending,
    next: AtomicU64,
    events: Mutex<Option<mpsc::UnboundedReceiver<Event>>>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Drop for Client {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

impl Client {
    /// `Ok(None)`: no instance is running.
    pub async fn connect(paths: &Paths) -> Result<Option<Client>> {
        let Ok(token) = std::fs::read_to_string(token_file(paths)) else { return Ok(None) };
        let name = socket_name(paths).map_err(|e| io_err("bad socket name", e))?;
        let Ok(conn) = Stream::connect(name).await else { return Ok(None) };
        #[allow(deprecated)]
        // the suggested `Arc` form gives the same halves; revisit with the next interprocess release
        let (recv, mut send) = conn.split();
        let hello = format!("{}\n", serde_json::json!({ "hello": token.trim() }));
        if send.write_all(hello.as_bytes()).await.is_err() {
            return Ok(None);
        }
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let (etx, erx) = mpsc::unbounded_channel();
        let writer = tokio::spawn(async move {
            while let Some(mut line) = rx.recv().await {
                line.push('\n');
                if send.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
            }
        });
        let p2 = pending.clone();
        let reader = tokio::spawn(async move {
            let mut lines = BufReader::new(recv).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let r = match serde_json::from_str::<Response>(&line) {
                    Ok(r) => r,
                    Err(e) => {
                        // Never leave a caller waiting on a reply we could not read.
                        #[derive(Deserialize)]
                        struct IdOnly {
                            id: Option<u64>,
                        }
                        let id = serde_json::from_str::<IdOnly>(&line).ok().and_then(|i| i.id);
                        if let Some(w) = id.and_then(|id| p2.lock().unwrap().remove(&id)) {
                            let _ =
                                w.send(Err(Error::other(format!("unreadable reply from the running instance: {e}"))));
                        }
                        continue;
                    }
                };
                if let Some(e) = r.event {
                    let _ = etx.send(e);
                    continue;
                }
                let Some(id) = r.id else { continue };
                let waiter = p2.lock().unwrap().remove(&id);
                if let Some(w) = waiter {
                    let _ = w.send(match (r.ok, r.err) {
                        (Some(ok), _) => Ok(ok),
                        (_, Some(e)) => Err(Error::new(e.kind, e.message)),
                        _ => Err(Error::other("empty reply")),
                    });
                }
            }
            // The owner went away: fail whatever is still waiting.
            for (_, w) in p2.lock().unwrap().drain() {
                let _ = w.send(Err(Error::transient("the running Lumiere Sync instance closed the connection")));
            }
        });
        let c =
            Client { tx, pending, next: AtomicU64::new(1), events: Mutex::new(Some(erx)), tasks: vec![writer, reader] };
        // Make sure it is really ours and speaks the same protocol.
        match tokio::time::timeout(Duration::from_secs(3), c.call(Command::Ping)).await {
            Ok(Ok(Reply::Pong { protocol, .. })) if protocol == PROTOCOL => Ok(Some(c)),
            Ok(Ok(Reply::Pong { .. })) => {
                Err(Error::other("a different version of Lumiere Sync is running; close it or update so both match"))
            }
            _ => Ok(None),
        }
    }

    pub async fn call(&self, cmd: Command) -> Result<Reply> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        let line = serde_json::to_string(&Request { id, cmd }).map_err(Error::other)?;
        if self.tx.send(line).is_err() {
            self.pending.lock().unwrap().remove(&id);
            return Err(Error::transient("the running Lumiere Sync instance is gone"));
        }
        rx.await.unwrap_or_else(|_| Err(Error::transient("the running Lumiere Sync instance is gone")))
    }

    /// Ask for events and take the receiving end (once).
    pub async fn subscribe(&self) -> Result<mpsc::UnboundedReceiver<Event>> {
        let rx = self.events.lock().unwrap().take().ok_or_else(|| Error::other("already subscribed"))?;
        self.call(Command::Subscribe).await?;
        Ok(rx)
    }
}

/// Either the engine in this process, or a connection to the process that has it.
pub enum Session {
    Local { engine: Engine, owner: Owner, paths: Paths, host: Arc<dyn Host> },
    Remote(Client),
}

impl Session {
    /// Connect to the running instance, or become it. `make_engine` is called
    /// only when this process becomes the owner.
    pub async fn open(
        paths: &Paths,
        host: Arc<dyn Host>,
        make_engine: impl FnOnce() -> Result<Engine>,
    ) -> Result<Session> {
        let mut make = Some(make_engine);
        for attempt in 0..40 {
            if let Some(c) = Client::connect(paths).await? {
                return Ok(Session::Remote(c));
            }
            if let Some(claim) = Owner::claim(paths)? {
                let engine = (make.take().ok_or_else(|| Error::other("engine already created"))?)()?;
                let owner = claim.serve(engine.clone(), host.clone())?;
                return Ok(Session::Local { engine, owner, paths: paths.clone(), host });
            }
            // Someone holds the lock but is not listening yet (starting up) or any more (shutting down).
            tokio::time::sleep(Duration::from_millis(50 + attempt * 10)).await;
        }
        Err(Error::other("another Lumiere Sync instance is running but does not answer; close it and try again"))
    }

    pub fn is_local(&self) -> bool {
        matches!(self, Session::Local { .. })
    }

    pub fn engine(&self) -> Option<&Engine> {
        match self {
            Session::Local { engine, .. } => Some(engine),
            Session::Remote(_) => None,
        }
    }

    pub async fn call(&self, cmd: Command) -> Result<Reply> {
        match self {
            Session::Local { engine, paths, host, .. } => dispatch(engine, paths, host.as_ref(), cmd).await,
            Session::Remote(c) => c.call(cmd).await,
        }
    }

    pub async fn subscribe(&self) -> Result<mpsc::UnboundedReceiver<Event>> {
        match self {
            Session::Remote(c) => c.subscribe().await,
            Session::Local { engine, .. } => {
                let mut sub = engine.subscribe();
                let (tx, rx) = mpsc::unbounded_channel();
                tokio::spawn(async move {
                    loop {
                        match sub.recv().await {
                            Ok(e) => {
                                if tx.send(e).is_err() {
                                    break;
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(_) => break,
                        }
                    }
                });
                Ok(rx)
            }
        }
    }

    /// Finish. An owning session first lets work that other processes handed
    /// to it complete, unless `now` is set; unfinished work stays resumable.
    pub async fn close(self, now: bool) {
        if let Session::Local { engine, owner, .. } = self {
            if !now {
                while engine.is_busy() || owner.clients() > 0 {
                    // Jobs waiting for an answer nobody here can give must not hold the process forever.
                    if owner.clients() == 0 && !engine.pending_questions().is_empty() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
            drop(owner);
            engine.shutdown().await;
        }
    }
}

// --- convenience wrappers shared by the CLI and the app ---

fn unexpected<T>(r: Reply) -> Result<T> {
    Err(Error::other(format!("unexpected reply: {r:?}")))
}

impl Session {
    pub async fn submit(&self, spec: JobSpec) -> Result<JobId> {
        match self.call(Command::Submit { spec: Box::new(spec) }).await? {
            Reply::Id { id } => Ok(id),
            r => unexpected(r),
        }
    }
    pub async fn jobs(&self) -> Result<Vec<JobView>> {
        match self.call(Command::Jobs).await? {
            Reply::Jobs { jobs } => Ok(jobs),
            r => unexpected(r),
        }
    }
    pub async fn job(&self, id: JobId) -> Result<Option<JobView>> {
        match self.call(Command::Job { id }).await? {
            Reply::Job { job } => Ok(job.map(|b| *b)),
            r => unexpected(r),
        }
    }
    pub async fn failed_items(&self, job: JobId, limit: u64) -> Result<Vec<ItemView>> {
        match self.call(Command::FailedItems { job, limit }).await? {
            Reply::Items { items } => Ok(items),
            r => unexpected(r),
        }
    }
    pub async fn items(&self, job: JobId, offset: u64, limit: u64) -> Result<Vec<ItemView>> {
        match self.call(Command::Items { job, offset, limit }).await? {
            Reply::Items { items } => Ok(items),
            r => unexpected(r),
        }
    }
    pub async fn questions(&self) -> Result<Vec<Question>> {
        match self.call(Command::Questions).await? {
            Reply::Questions { questions } => Ok(questions),
            r => unexpected(r),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_compared_whole() {
        assert!(same_token("abc123", "abc123"));
        assert!(same_token("", ""));
        for (given, ours) in [
            ("abc124", "abc123"),
            ("xbc123", "abc123"),
            ("abc12", "abc123"),
            ("abc1234", "abc123"),
            ("", "abc123"),
            ("a", ""),
        ] {
            assert!(!same_token(given, ours), "{given:?} was taken for {ours:?}");
        }
    }

    #[tokio::test]
    async fn a_line_is_never_held_beyond_the_limit() {
        let mut input = Vec::new();
        input.extend_from_slice(b"short\r\n");
        input.extend(std::iter::repeat_n(b'x', 1000));
        input.extend_from_slice(b"\nexactly10\nafter\n");
        input.extend(std::iter::repeat_n(b'y', 500));
        let mut r = tokio::io::BufReader::with_capacity(16, &input[..]);
        assert!(matches!(read_line_bounded(&mut r, 10).await.unwrap(), Line::Text(l) if l == "short"));
        assert!(matches!(read_line_bounded(&mut r, 10).await.unwrap(), Line::TooLong));
        assert!(matches!(read_line_bounded(&mut r, 10).await.unwrap(), Line::Text(l) if l == "exactly10"));
        assert!(matches!(read_line_bounded(&mut r, 10).await.unwrap(), Line::Text(l) if l == "after"));
        // An over-long last line without an end is the end of the connection.
        assert!(matches!(read_line_bounded(&mut r, 10).await.unwrap(), Line::End));
        // Bytes that are not text are an error, as before.
        let mut r = tokio::io::BufReader::new(&b"\xff\xfe\n"[..]);
        assert!(read_line_bounded(&mut r, 10).await.is_err());
    }
}
