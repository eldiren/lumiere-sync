//! FTP and FTPS storage backend (spec §4.3 BE-4).
//!
//! One control connection carries one transfer at a time, so the backend keeps
//! a small pool of logged-in connections and every operation checks one out.
//! What the server can do is read from `FEAT` once and declared through
//! [`Capabilities`]; listing prefers `MLSD`/`MLST` and falls back to `LIST`.

mod conn;
mod parse;
mod writer;

/// Fuzz-style tests of the listing parsers (spec §12.2).
#[cfg(test)]
#[path = "fuzz.rs"]
mod fuzz;

use std::collections::VecDeque;
use std::fmt;
use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use bytes::Bytes;
use futures::StreamExt;
use ls_vfs::{
    Backend, ByteStream, Capabilities, DeleteItem, Entry, EntryKind, EntryStream, Error, ErrorKind, MtimeSupport,
    ParallelWrite, PartWriter, RenameSupport, Result, VPath, VersionPin, WriteOptions, check_untrusted_name,
};
use suppaftp::Status;
use tokio::io::AsyncReadExt;

use conn::{Connector, Fail, IO_TIMEOUT, Lease, Pool, Wire, Xfer, io_error, op};
use parse::{Item, ItemKind, ServerFeatures};

/// How the control and data connections are protected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FtpSecurity {
    /// `AUTH TLS` on the normal port. Falls back to plain FTP only when
    /// [`FtpConfig::allow_plain_fallback`] is set and the server has no TLS.
    #[default]
    ExplicitTls,
    /// TLS from the first byte (usually port 990).
    ImplicitTls,
    /// No encryption.
    Plain,
}

#[derive(Clone)]
pub struct FtpConfig {
    pub host: String,
    pub port: u16,
    /// Empty for anonymous access.
    pub user: String,
    pub password: String,
    pub security: FtpSecurity,
    pub allow_plain_fallback: bool,
    /// Skip certificate verification (self-signed servers). Off by default.
    pub accept_invalid_certs: bool,
    /// The folder to show first. Relative paths (and the empty string) start
    /// from the login folder. Paths always begin at the server's `/`.
    pub root: String,
    /// Size of the connection pool.
    pub max_connections: usize,
    pub passive: bool,
    pub connect_timeout: Duration,
}

impl Default for FtpConfig {
    fn default() -> Self {
        Self {
            host: String::new(),
            port: 21,
            user: String::new(),
            password: String::new(),
            security: FtpSecurity::ExplicitTls,
            allow_plain_fallback: false,
            accept_invalid_certs: false,
            root: String::new(),
            max_connections: 4,
            passive: true,
            connect_timeout: Duration::from_secs(20),
        }
    }
}

impl fmt::Debug for FtpConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FtpConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("password", &"<redacted>")
            .field("security", &self.security)
            .field("allow_plain_fallback", &self.allow_plain_fallback)
            .field("accept_invalid_certs", &self.accept_invalid_certs)
            .field("root", &self.root)
            .field("max_connections", &self.max_connections)
            .field("passive", &self.passive)
            .field("connect_timeout", &self.connect_timeout)
            .finish()
    }
}

pub(crate) struct Inner {
    pub(crate) pool: Pool,
    caps: Capabilities,
    pub(crate) feats: ServerFeatures,
    /// The folder to show first.
    start: VPath,
    encrypted: bool,
    endpoint: String,
    display: String,
}

/// An FTP or FTPS server as a [`Backend`].
#[derive(Clone)]
pub struct FtpBackend {
    inner: Arc<Inner>,
}

impl fmt::Debug for FtpBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FtpBackend")
            .field("endpoint", &self.inner.endpoint)
            .field("encrypted", &self.inner.encrypted)
            .field("start", &self.inner.start)
            .finish()
    }
}

/// Entries per listing batch.
const LIST_BATCH: usize = 500;
/// Largest block handed to the caller from a download.
const READ_CHUNK: u64 = 256 * 1024;

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

fn item_to_entry(dir: &VPath, it: Item) -> Option<Entry> {
    let kind = match it.kind {
        ItemKind::File => EntryKind::File,
        ItemKind::Dir => EntryKind::Dir,
        ItemKind::Symlink => EntryKind::Symlink,
        ItemKind::Skip => return None,
    };
    // SEC-4: a server-supplied name must be a single, harmless component.
    check_untrusted_name(&it.name).ok()?;
    let path = dir.join(&it.name).ok()?;
    if path.name() != it.name {
        return None;
    }
    let mut e = Entry::new(path, kind, it.size).with_mtime(it.mtime_ms);
    e.unix_mode = it.unix_mode;
    e.link_target = it.link_target;
    e.file_id = it.unique;
    Some(e)
}

impl FtpBackend {
    /// Connect, log in and read the server's features. Fails with
    /// [`ErrorKind::Auth`] for bad credentials and [`ErrorKind::Untrusted`]
    /// when the certificate does not verify or TLS is required but missing.
    pub async fn connect(cfg: FtpConfig) -> Result<Self> {
        Self::connect_ignoring_features(cfg, &[]).await
    }

    /// Like [`connect`](Self::connect) but pretends the server did not
    /// advertise the named `FEAT` entries (e.g. `MLST`), for testing the
    /// fallbacks and for working around servers with broken extensions.
    #[doc(hidden)]
    pub async fn connect_ignoring_features(cfg: FtpConfig, ignore: &[&str]) -> Result<Self> {
        if cfg.host.is_empty() {
            return Err(Error::new(ErrorKind::InvalidPath, "FTP host is empty"));
        }
        let size = cfg.max_connections.max(1);
        let user = if cfg.user.is_empty() { "anonymous".to_string() } else { cfg.user.clone() };
        let endpoint = format!("ftp:{user}@{}:{}", cfg.host, cfg.port);
        let host = cfg.host.clone();
        let (connector, first) = Connector::first(cfg, ignore).await?;
        let neg = connector.neg.clone();
        let start = VPath::parse(&neg.base)?;
        let encrypted = neg.wire != Wire::Plain;
        let feats = neg.feats;

        let mut caps = Capabilities::minimal();
        caps.rename = RenameSupport::Atomic;
        // POSIX-backed servers (vsftpd, ProFTPD, Pure-FTPd) replace the target of RNTO.
        caps.rename_overwrites = true;
        caps.server_copy = None;
        caps.range_read = feats.rest_stream;
        caps.parallel_write = ParallelWrite::None;
        caps.real_directories = true;
        caps.set_mtime = if feats.mfmt { MtimeSupport::Native } else { MtimeSupport::None };
        caps.max_connections_hint = size;
        // A batch shares one connection, so larger batches save round trips.
        caps.delete_batch = 100;

        let display = format!("{}://{host}", if encrypted { "ftps" } else { "ftp" });
        let pool = Pool::new(connector, first, size);
        Ok(Self { inner: Arc::new(Inner { pool, caps, feats, start, encrypted, endpoint, display }) })
    }

    /// Control connections opened since `connect`, for diagnostics and tests.
    #[doc(hidden)]
    pub fn connections_opened(&self) -> usize {
        self.inner.pool.opened()
    }

    /// False for plain FTP: the UI shows a persistent "not encrypted" badge (BE-4).
    pub fn is_encrypted(&self) -> bool {
        self.inner.encrypted
    }
}

impl Inner {
    /// Absolute server path for `p`.
    pub(crate) fn abs(&self, p: &VPath) -> Result<String> {
        if p.as_str().contains(['\r', '\n']) {
            return Err(Error::new(ErrorKind::InvalidPath, "FTP names cannot contain line breaks"));
        }
        Ok(if p.is_root() { "/".to_string() } else { format!("/{}", p.as_str()) })
    }

    pub(crate) async fn stat_on(&self, l: &mut Lease, p: &VPath) -> Result<Entry> {
        if p.is_root() {
            return Ok(Entry::dir(p.clone()));
        }
        let abs = self.abs(p)?;
        let not_found = |f: Fail| f.into_error(ErrorKind::NotFound).context(format!("{}", p));
        if self.feats.mlsx {
            let line = op!(*l, |ftp| ftp.mlst(Some(&abs))).map_err(not_found)?;
            let it = parse::parse_mlsx(&line).ok_or_else(|| Error::other(format!("unreadable MLST reply for {p}")))?;
            let kind = match it.kind {
                ItemKind::File => EntryKind::File,
                // MLST of a folder may call it "cdir".
                ItemKind::Dir | ItemKind::Skip => EntryKind::Dir,
                ItemKind::Symlink => EntryKind::Symlink,
            };
            let mut e =
                Entry::new(p.clone(), kind, if kind == EntryKind::Dir { 0 } else { it.size }).with_mtime(it.mtime_ms);
            e.unix_mode = it.unix_mode;
            e.link_target = it.link_target;
            e.file_id = it.unique;
            return Ok(e);
        }
        // No MLST: a folder is something we can CWD into (some servers answer
        // SIZE for folders too), a file is something with a SIZE.
        match op!(*l, |ftp| ftp.cwd(&abs)) {
            Ok(()) => return Ok(Entry::dir(p.clone())),
            Err(f) if !f.is_reply() || f.broken => return Err(f.into_error(ErrorKind::NotFound)),
            Err(_) => {}
        }
        let reply = op!(*l, |ftp| ftp.custom_command(format!("SIZE {abs}"), &[Status::File])).map_err(not_found)?;
        let body = String::from_utf8_lossy(&reply.body).into_owned();
        let size: u64 = parse::reply_value(&body)
            .and_then(|v| v.parse().ok())
            .ok_or_else(|| Error::other(format!("unreadable SIZE reply for {p}")))?;
        let mtime = self.mdtm_on(l, &abs).await?;
        Ok(Entry::file(p.clone(), size).with_mtime(mtime))
    }

    /// `MDTM`, if the server has it. A refusal is `None`, not an error.
    async fn mdtm_on(&self, l: &mut Lease, abs: &str) -> Result<Option<i64>> {
        if !self.feats.mdtm {
            return Ok(None);
        }
        match op!(*l, |ftp| ftp.custom_command(format!("MDTM {abs}"), &[Status::File])) {
            Ok(r) => Ok(parse::reply_value(&String::from_utf8_lossy(&r.body)).and_then(parse::parse_time_val)),
            Err(f) if f.is_reply() && !f.broken => Ok(None),
            Err(f) => Err(f.into_error(ErrorKind::NotFound)),
        }
    }

    pub(crate) async fn stat_opt_on(&self, l: &mut Lease, p: &VPath) -> Result<Option<Entry>> {
        match self.stat_on(l, p).await {
            Ok(e) => Ok(Some(e)),
            Err(e) if e.kind == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// An empty listing does not prove the folder exists: several servers
    /// answer a listing of a missing folder with an empty, successful one.
    async fn require_dir(&self, l: &mut Lease, p: &VPath) -> Result<()> {
        match self.stat_on(l, p).await {
            Ok(e) if e.is_dir() => Ok(()),
            Ok(_) => Err(Error::new(ErrorKind::NotFound, format!("not a folder: {p}"))),
            Err(e) => Err(e),
        }
    }

    async fn list_dir_on(&self, l: &mut Lease, p: &VPath) -> Result<Vec<Entry>> {
        let abs = self.abs(p)?;
        let not_found = |f: Fail| f.into_error(ErrorKind::NotFound).context(format!("listing {p}"));
        if self.feats.mlsx {
            let lines = op!(*l, |ftp| ftp.mlsd(Some(&abs))).map_err(not_found)?;
            let items: Vec<Item> = lines.iter().filter_map(|line| parse::parse_mlsx(line)).collect();
            if items.is_empty() {
                self.require_dir(l, p).await?;
            }
            return Ok(items.into_iter().filter_map(|it| item_to_entry(p, it)).collect());
        }
        // LIST of the current folder: path arguments to LIST are unreliable
        // (spaces, option parsing), CWD is not.
        op!(*l, |ftp| ftp.cwd(&abs)).map_err(not_found)?;
        let lines = op!(*l, |ftp| ftp.list(None)).map_err(not_found)?;
        let now = now_ms();
        let mut out = Vec::new();
        for it in lines.iter().filter_map(|line| parse::parse_list_line(line, now)) {
            let Some(mut e) = item_to_entry(p, it) else { continue };
            if e.is_file() && self.feats.mdtm {
                // LIST times have minute precision in the server's time zone;
                // ask for the real one so entries agree with `stat`.
                if let Ok(child) = self.abs(&e.path) {
                    e.mtime_ms = self.mdtm_on(l, &child).await?;
                }
            }
            out.push(e);
        }
        Ok(out)
    }

    /// `RNFR`/`RNTO`. With `replace`, a target file the server refuses to
    /// overwrite is deleted first.
    pub(crate) async fn rename_on(&self, l: &mut Lease, from: &VPath, to: &VPath, replace: bool) -> Result<()> {
        let (a, b) = (self.abs(from)?, self.abs(to)?);
        let first = match op!(*l, |ftp| ftp.rename(a.as_str(), b.as_str())) {
            Ok(()) => return Ok(()),
            Err(f) => f,
        };
        if !first.is_reply() || first.broken || !replace {
            return Err(first.into_error(ErrorKind::NotFound).context(format!("renaming {from}")));
        }
        match self.stat_opt_on(l, to).await? {
            Some(e) if !e.is_dir() => {}
            _ => return Err(first.into_error(ErrorKind::NotFound).context(format!("renaming {from}"))),
        }
        op!(*l, |ftp| ftp.rm(&b))
            .map_err(|f| f.into_error(ErrorKind::PermissionDenied).context(format!("replacing {to}")))?;
        op!(*l, |ftp| ftp.rename(a.as_str(), b.as_str()))
            .map_err(|f| f.into_error(ErrorKind::PermissionDenied).context(format!("renaming {from}")))
    }

    /// Delete one file or empty folder.
    pub(crate) async fn delete_on(&self, l: &mut Lease, p: &VPath, is_dir: bool) -> Result<()> {
        if p.is_root() {
            return Err(Error::new(ErrorKind::PermissionDenied, "refusing to delete the backend root"));
        }
        let abs = self.abs(p)?;
        let r = if is_dir { op!(*l, |ftp| ftp.rmdir(&abs)) } else { op!(*l, |ftp| ftp.rm(&abs)) };
        let f = match r {
            Ok(()) => return Ok(()),
            Err(f) => f,
        };
        if !f.is_reply() || f.broken {
            return Err(f.into_error(ErrorKind::NotFound));
        }
        // Servers disagree on the reply for a missing file; look instead.
        let mut err = f.into_error(ErrorKind::Other).context(format!("deleting {p}"));
        match self.stat_opt_on(l, p).await {
            Ok(None) => err.kind = ErrorKind::NotFound,
            Ok(Some(_)) if err.kind == ErrorKind::NotFound || err.kind == ErrorKind::Transient => {
                err.kind = ErrorKind::Other
            }
            _ => {}
        }
        Err(err)
    }

    pub(crate) async fn set_mtime_on(&self, l: &mut Lease, p: &VPath, mtime_ms: i64) -> Result<()> {
        let abs = self.abs(p)?;
        let cmd = format!("MFMT {} {abs}", parse::format_time_val(mtime_ms));
        op!(*l, |ftp| ftp.custom_command(cmd, &[Status::File]))
            .map(|_| ())
            .map_err(|f| f.into_error(ErrorKind::NotFound).context(format!("setting the time of {p}")))
    }

    /// Read the next block of a download of which `left` bytes remain. The
    /// transfer is settled before the last block is returned, so the
    /// connection is reusable even if the caller stops polling once it has
    /// every byte.
    async fn read_block(
        &self,
        l: &mut Lease,
        xfer: &mut Option<Xfer>,
        left: &mut u64,
        to_eof: bool,
        path: &VPath,
    ) -> Result<Bytes> {
        let Some(x) = xfer.as_mut() else {
            return Err(Error::other("download already finished"));
        };
        let mut buf = vec![0u8; (*left).min(READ_CHUNK) as usize];
        match tokio::time::timeout(IO_TIMEOUT, x.read(&mut buf)).await {
            Ok(Ok(0)) => {
                // The data connection ended early; the control connection says why.
                let verdict = match xfer.take() {
                    Some(x) => tokio::time::timeout(Duration::from_secs(15), x.finish()).await,
                    None => Ok(Ok(())),
                };
                Err(match verdict {
                    Ok(Err(suppaftp::FtpError::UnexpectedResponse(r))) => {
                        let f = Fail::from_ftp(suppaftp::FtpError::UnexpectedResponse(r));
                        l.busy = false;
                        l.broken |= f.broken;
                        f.into_error(ErrorKind::NotFound).context(format!("reading {path}"))
                    }
                    other => {
                        if matches!(other, Ok(Ok(()))) {
                            l.busy = false;
                        } else {
                            l.broken = true;
                        }
                        Error::transient(format!("reading {path}: the server sent {left} bytes fewer than requested"))
                    }
                })
            }
            Ok(Ok(n)) => {
                buf.truncate(n);
                *left -= n as u64;
                if *left == 0
                    && let Some(x) = xfer.take()
                {
                    self.settle_read(l, x, to_eof).await;
                }
                Ok(Bytes::from(buf))
            }
            Ok(Err(e)) => {
                l.broken = true;
                Err(io_error(e, &format!("reading {path}")))
            }
            Err(_) => {
                l.broken = true;
                Err(Error::transient(format!("reading {path}: timed out")))
            }
        }
    }

    /// Finish a download whose bytes have all arrived, leaving the control
    /// connection ready for reuse where that can be done safely.
    async fn settle_read(&self, l: &mut Lease, mut xfer: Xfer, to_eof: bool) {
        let mut at_eof = false;
        if to_eof {
            let mut one = [0u8; 1];
            at_eof = matches!(tokio::time::timeout(Duration::from_secs(5), xfer.read(&mut one)).await, Ok(Ok(0)));
        }
        // Closing the data socket ends the transfer: the server answers 226 if
        // it had already sent everything, 426 if we cut it short. Either way
        // exactly one reply arrives and the control connection stays in sync.
        let closed = match tokio::time::timeout(Duration::from_secs(15), xfer.finish()).await {
            Ok(Ok(())) => true,
            Ok(Err(suppaftp::FtpError::UnexpectedResponse(r))) => r.status.code() != 421 && r.status.code() != 0,
            _ => false,
        };
        if !closed {
            l.broken = true;
            return;
        }
        l.busy = false;
        if !at_eof {
            // Some servers keep the REST offset after an interrupted transfer;
            // clear it so the next transfer on this connection starts at 0.
            if op!(*l, |ftp| ftp.custom_command("REST 0", &[Status::RequestFilePending])).is_err() {
                l.broken = true;
            }
        }
    }
}

#[async_trait]
impl Backend for FtpBackend {
    fn capabilities(&self) -> &Capabilities {
        &self.inner.caps
    }

    fn endpoint_id(&self) -> String {
        self.inner.endpoint.clone()
    }

    fn start_folder(&self) -> VPath {
        self.inner.start.clone()
    }

    fn display_name(&self) -> String {
        self.inner.display.clone()
    }

    async fn stat(&self, p: &VPath) -> Result<Entry> {
        let mut l = self.inner.pool.get().await?;
        self.inner.stat_on(&mut l, p).await
    }

    fn list(&self, p: &VPath, recursive: bool) -> EntryStream {
        let inner = self.inner.clone();
        let root = p.clone();
        Box::pin(async_stream::stream! {
            let mut queue = VecDeque::from([root.clone()]);
            while let Some(dir) = queue.pop_front() {
                // One connection per folder, released while the caller
                // digests the batch.
                let listed = async {
                    let mut tries = 0;
                    loop {
                        let mut l = inner.pool.get().await?;
                        let r = inner.list_dir_on(&mut l, &dir).await;
                        drop(l);
                        // A server with few data ports answers 425 until one is free again. That
                        // must not end the listing of a whole tree.
                        match r {
                            Err(e) if e.is_retryable() && tries < 3 => {
                                tokio::time::sleep(Duration::from_millis(300 << tries)).await;
                                tries += 1;
                            }
                            r => break r,
                        }
                    }
                }
                .await;
                match listed {
                    Ok(entries) => {
                        if recursive {
                            queue.extend(entries.iter().filter(|e| e.is_dir()).map(|e| e.path.clone()));
                        }
                        for chunk in entries.chunks(LIST_BATCH) {
                            yield Ok(chunk.to_vec());
                        }
                    }
                    // A subfolder that vanished while we walked is not an error.
                    Err(e) if e.kind == ErrorKind::NotFound && dir != root => {}
                    Err(e) => {
                        yield Err(e);
                        return;
                    }
                }
            }
        })
    }

    async fn read_range(&self, p: &VPath, r: Range<u64>, pin: &VersionPin) -> Result<ByteStream> {
        let inner = self.inner.clone();
        if p.is_root() {
            return Err(Error::other("cannot read a folder"));
        }
        let abs = inner.abs(p)?;
        let mut l = inner.pool.get().await?;
        let mut known_size = None;
        if !pin.is_empty() {
            let e = inner.stat_on(&mut l, p).await?;
            if e.is_dir() {
                return Err(Error::other(format!("cannot read a folder: {p}")));
            }
            if !pin.matches(&e) {
                return Err(Error::new(ErrorKind::Changed, format!("{p} changed on the server since it was listed")));
            }
            known_size = Some(e.size);
        }
        if r.start >= r.end {
            return Ok(futures::stream::empty().boxed());
        }
        if r.start > 0 && !inner.caps.range_read {
            return Err(Error::new(ErrorKind::RangeNotSupported, "this FTP server cannot resume downloads (no REST)"));
        }
        let start =
            usize::try_from(r.start).map_err(|_| Error::new(ErrorKind::RangeNotSupported, "offset too large"))?;
        op!(l, |ftp| ftp.resume_transfer(start)).map_err(|f| f.into_error(ErrorKind::Other))?;
        let xfer = op!(l, |ftp| ftp.retr_as_stream(&abs)).map_err(|f| {
            if r.start > 0 && matches!(f.code, Some(500 | 501 | 502 | 504 | 554 | 555)) {
                Error::new(ErrorKind::RangeNotSupported, format!("server refused to resume: {}", f.text))
            } else {
                f.into_error(ErrorKind::NotFound).context(format!("reading {p}"))
            }
        })?;
        // From here the connection is mid-transfer until it is settled.
        l.busy = true;
        let to_eof = known_size.is_some_and(|s| r.end >= s);
        let path = p.clone();
        let mut xfer = Some(xfer);
        let mut left = r.end - r.start;
        // Fetch the first block before returning: some servers accept RETR
        // and only then report that the file is missing.
        let first = inner.read_block(&mut l, &mut xfer, &mut left, to_eof, &path).await?;
        Ok(Box::pin(async_stream::stream! {
            yield Ok(first);
            while left > 0 {
                match inner.read_block(&mut l, &mut xfer, &mut left, to_eof, &path).await {
                    Ok(block) => yield Ok(block),
                    Err(e) => {
                        yield Err(e);
                        return;
                    }
                }
            }
        }))
    }

    async fn begin_write(&self, p: &VPath, o: WriteOptions) -> Result<Box<dyn PartWriter>> {
        writer::begin(self.inner.clone(), p, o).await
    }

    async fn mkdir(&self, p: &VPath) -> Result<()> {
        if p.is_root() {
            return Ok(());
        }
        let inner = &self.inner;
        let abs = inner.abs(p)?;
        let mut l = inner.pool.get().await?;
        // Usually only the last component is missing.
        let first = match op!(l, |ftp| ftp.mkdir(&abs)) {
            Ok(()) => return Ok(()),
            Err(f) if !f.is_reply() || f.broken => return Err(f.into_error(ErrorKind::PermissionDenied)),
            Err(f) => f,
        };
        match inner.stat_opt_on(&mut l, p).await? {
            Some(e) if e.is_dir() => return Ok(()),
            Some(_) => return Err(Error::new(ErrorKind::AlreadyExists, format!("a file is in the way: {p}"))),
            None => {}
        }
        // Create the parents top-down; "already there" replies are expected.
        let mut cur = VPath::root();
        let mut last = Some(first);
        for comp in p.components() {
            cur = cur.join(comp)?;
            let a = inner.abs(&cur)?;
            last = match op!(l, |ftp| ftp.mkdir(&a)) {
                Ok(()) => None,
                Err(f) if !f.is_reply() || f.broken => return Err(f.into_error(ErrorKind::PermissionDenied)),
                Err(f) => Some(f),
            };
        }
        match last {
            None => Ok(()),
            Some(f) => match inner.stat_opt_on(&mut l, p).await? {
                Some(e) if e.is_dir() => Ok(()),
                _ => Err(f.into_error(ErrorKind::PermissionDenied).context(format!("creating folder {p}"))),
            },
        }
    }

    async fn delete(&self, items: &[DeleteItem]) -> Vec<Result<()>> {
        let mut out = Vec::with_capacity(items.len());
        let mut lease: Option<Lease> = None;
        for item in items {
            let mut l = match lease.take() {
                Some(l) if !l.broken => l,
                _ => match self.inner.pool.get().await {
                    Ok(l) => l,
                    Err(e) => {
                        out.push(Err(e));
                        continue;
                    }
                },
            };
            out.push(self.inner.delete_on(&mut l, &item.path, item.is_dir).await);
            lease = Some(l);
        }
        out
    }

    async fn native_rename(&self, from: &VPath, to: &VPath, overwrite: bool) -> Result<()> {
        if from.is_root() || to.is_root() {
            return Err(Error::new(ErrorKind::InvalidPath, "cannot rename the backend root"));
        }
        if from == to {
            return Ok(());
        }
        let mut l = self.inner.pool.get().await?;
        if !overwrite && self.inner.stat_opt_on(&mut l, to).await?.is_some() {
            return Err(Error::new(ErrorKind::AlreadyExists, format!("already exists: {to}")));
        }
        self.inner.rename_on(&mut l, from, to, overwrite).await
    }

    async fn set_mtime(&self, p: &VPath, mtime_ms: i64) -> Result<()> {
        if !self.inner.feats.mfmt {
            return Err(Error::unsupported("setting modification time (server has no MFMT)"));
        }
        let mut l = self.inner.pool.get().await?;
        self.inner.set_mtime_on(&mut l, p, mtime_ms).await
    }

    async fn close(&self) {
        self.inner.pool.close_idle().await;
    }
}
