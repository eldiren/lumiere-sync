//! [`ls_vfs::Backend`] over the SFTP connection pool.

use crate::SftpConfig;
use crate::conn::{Conn, OpenHandle, Shared};
use crate::errors::is_status;
use crate::pool::{Lease, Pool};
use crate::window::Window;
use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use futures::stream::{FuturesOrdered, FuturesUnordered};
use futures::{FutureExt, StreamExt};
use ls_vfs::{
    Backend, ByteStream, Capabilities, CopyLimits, DeleteItem, Entry, EntryKind, EntryStream, Error, ErrorKind,
    MtimeSupport, NameRules, ParallelWrite, PartWriter, RenameSupport, Result, VPath, VersionPin, WriteLayout,
    WriteOptions, check_untrusted_name,
};
use russh_sftp::protocol::{FileAttributes, FileType, OpenFlags, Packet, SftpString, StatusCode};
use std::collections::VecDeque;
use std::hash::{BuildHasher, Hasher};
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

/// Entries per listing batch (UI-3: render before the listing completes).
const LIST_BATCH: usize = 500;
/// Folders read at the same time during a recursive listing.
const LIST_PARALLEL_DIRS: usize = 8;
/// Requests kept in flight for batched metadata work (delete, readlink).
const META_PIPELINE: usize = 32;
const PART_SUFFIX: &str = ".lspart";

struct Inner {
    pool: Arc<Pool>,
    caps: Capabilities,
    /// The folder to show first.
    start: VPath,
    endpoint_id: String,
    display_name: String,
    temp_counter: AtomicU64,
}

/// SFTP storage backend. Cheap to clone; clones share the connection pool.
#[derive(Clone)]
pub struct SftpBackend {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for SftpBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SftpBackend")
            .field("endpoint", &self.inner.endpoint_id)
            .field("start", &self.inner.start)
            .finish()
    }
}

fn entry_from(path: VPath, attrs: &FileAttributes) -> Entry {
    let kind = match attrs.file_type() {
        FileType::Dir => EntryKind::Dir,
        FileType::Symlink => EntryKind::Symlink,
        // Devices, sockets and servers that send no type bits: treat as files.
        FileType::File | FileType::Other => EntryKind::File,
    };
    let size = if kind == EntryKind::Dir { 0 } else { attrs.size.unwrap_or(0) };
    let mut e = Entry::new(path, kind, size);
    e.mtime_ms = attrs.mtime.map(|s| i64::from(s) * 1000);
    e.unix_mode = attrs.permissions.map(|p| p & 0o7777);
    e
}

fn mtime_attrs(mtime_ms: i64) -> Result<FileAttributes> {
    let secs = u32::try_from(mtime_ms.div_euclid(1000))
        .map_err(|_| Error::new(ErrorKind::Unsupported, "SFTP cannot store a modification time outside 1970..2106"))?;
    // The protocol only sets access and modification time together.
    Ok(FileAttributes { atime: Some(secs), mtime: Some(secs), ..FileAttributes::empty() })
}

fn random_id() -> u64 {
    // `RandomState` is seeded from the OS for every instance.
    std::collections::hash_map::RandomState::new().build_hasher().finish()
}

impl Inner {
    fn remote(&self, p: &VPath) -> String {
        if p.is_root() { "/".to_string() } else { format!("/{}", p.as_str()) }
    }

    async fn lstat_on(&self, conn: &Conn, p: &VPath) -> Result<Entry> {
        let remote = self.remote(p);
        let started = Instant::now();
        let attrs = conn.sftp.lstat(remote.as_str()).await.map_err(|e| conn.fail(e, &format!("stat {p}")))?.attrs;
        conn.note_rtt(started.elapsed());
        let mut entry = entry_from(p.clone(), &attrs);
        if entry.kind == EntryKind::Symlink {
            entry.link_target = read_link(conn, &remote).await;
        }
        Ok(entry)
    }

    async fn exists_on(&self, conn: &Conn, p: &VPath) -> Result<bool> {
        match conn.sftp.lstat(self.remote(p).as_str()).await {
            Ok(_) => Ok(true),
            Err(e) if is_status(&e, StatusCode::NoSuchFile) => Ok(false),
            Err(e) => Err(conn.fail(e, &format!("stat {p}"))),
        }
    }

    /// Rename `from` to `to` (remote paths). `overwrite` replaces an existing target.
    async fn rename_on(&self, conn: &Conn, from: &str, to: &str, overwrite: bool, what: &str) -> Result<()> {
        if !overwrite {
            return match conn.sftp.rename(from, to).await {
                Ok(_) => Ok(()),
                Err(e) => {
                    // SFTP v3 only says "failure"; name the usual reason when it applies.
                    let clash = is_status(&e, StatusCode::Failure) && conn.sftp.lstat(to).await.is_ok();
                    let err = conn.fail(e, what);
                    Err(if clash { Error::new(ErrorKind::AlreadyExists, err.message) } else { err })
                }
            };
        }
        if conn.feats.posix_rename {
            // BE-3: atomic replace.
            return conn.sftp.posix_rename(from, to).await.map(|_| ()).map_err(|e| conn.fail(e, what));
        }
        // Without the extension a rename onto an existing file fails on most
        // servers: remove the target and try again (not atomic).
        let first = match conn.sftp.rename(from, to).await {
            Ok(_) => return Ok(()),
            Err(e) => e,
        };
        // Only when the target really is what stands in the way: never delete it
        // because the source is missing or the connection failed.
        let blocked = is_status(&first, StatusCode::Failure)
            && conn.sftp.lstat(from).await.is_ok()
            && conn.sftp.lstat(to).await.is_ok_and(|a| !a.attrs.is_dir());
        if !blocked || conn.sftp.remove(to).await.is_err() {
            return Err(conn.fail(first, what));
        }
        conn.sftp.rename(from, to).await.map(|_| ()).map_err(|e| conn.fail(e, what))
    }

    fn temp_name(&self, final_name: &str) -> String {
        let n = self.temp_counter.fetch_add(1, Ordering::Relaxed);
        format!("{final_name}.{:012x}{PART_SUFFIX}", random_id().wrapping_add(n) & 0xffff_ffff_ffff)
    }
}

async fn read_link(conn: &Conn, remote: &str) -> Option<String> {
    let name = conn.sftp.readlink(remote).await.ok()?;
    name.files.first().map(|f| f.filename.to_string_lossy().into_owned())
}

impl SftpBackend {
    /// Open the first connection (verifying the host key and the login) and
    /// detect what the server offers. Further connections open on demand.
    pub async fn connect(cfg: SftpConfig) -> Result<Self> {
        if cfg.host.trim().is_empty() {
            return Err(Error::new(ErrorKind::InvalidPath, "no host name given"));
        }
        // Every connection signs in by itself, and a one-time code is good for one sign-in: more
        // connections would ask the person for more codes.
        let asks = matches!(cfg.auth, crate::SftpAuth::KeyboardInteractive(_));
        let size = if asks { 1 } else { cfg.max_connections.max(1) };
        let endpoint_id = format!("sftp:{}@{}:{}", cfg.user, cfg.host, cfg.port);
        let display_name =
            if cfg.port == 22 { format!("sftp://{}", cfg.host) } else { format!("sftp://{}:{}", cfg.host, cfg.port) };
        let root = cfg.root.clone();
        let pool = Pool::new(Arc::new(Shared::new(cfg)), size);
        let conn = pool.meta().await?;

        // "" = wherever the server puts us (normally the home folder).
        let ask = if root.is_empty() { "." } else { root.as_str() };
        let resolved = conn
            .sftp
            .realpath(ask)
            .await
            .map_err(|e| conn.fail(e, &format!("resolving the remote folder '{ask}'")))?
            .files
            .into_iter()
            .next()
            .map(|f| f.filename.to_string_lossy().into_owned())
            .unwrap_or_else(|| ask.to_string());
        let start = VPath::parse(&resolved)?;

        let mut caps = Capabilities::minimal();
        caps.rename = RenameSupport::Atomic;
        // We refuse to replace a target unless asked to (BE-3).
        caps.rename_overwrites = false;
        caps.server_copy = conn.feats.copy_data.then_some(CopyLimits { max_single: None, multipart_copy: false });
        caps.range_read = true;
        caps.parallel_write = ParallelWrite::Offset;
        caps.real_directories = true;
        caps.set_mtime = MtimeSupport::Native;
        caps.max_connections_hint = size;
        caps.name_rules = NameRules::Posix;
        caps.delete_batch = 1000;
        drop(conn);

        Ok(Self {
            inner: Arc::new(Inner { pool, caps, start, endpoint_id, display_name, temp_counter: AtomicU64::new(0) }),
        })
    }

    /// SSH connections currently open (for diagnostics and tests).
    pub fn open_connections(&self) -> usize {
        self.inner.pool.connected()
    }

    /// SSH connections established so far, replacements included.
    pub fn connections_opened(&self) -> usize {
        self.inner.pool.opened()
    }
}

// ---------------------------------------------------------------- listing

/// Read one folder, sending batches to `tx`. Returns the sub-folders found.
async fn list_dir(
    inner: &Inner,
    conn: &Arc<Conn>,
    dir: VPath,
    tx: &tokio::sync::mpsc::Sender<Result<Vec<Entry>>>,
) -> Result<Vec<VPath>> {
    let remote = inner.remote(&dir);
    let what = format!("listing {dir}");
    let handle = OpenHandle::opendir(conn, &remote, &what).await?;
    let mut subdirs = Vec::new();
    let mut batch: Vec<Entry> = Vec::new();
    let gone = || Error::cancelled();
    loop {
        let files = match conn.sftp.readdir(handle.handle.clone()).await {
            Ok(name) => name.files,
            Err(e) if is_status(&e, StatusCode::Eof) => break,
            Err(e) => return Err(conn.fail(e, &what)),
        };
        if files.is_empty() {
            // A server that answers with zero names instead of EOF would loop forever.
            break;
        }
        let mut page: Vec<Entry> = Vec::with_capacity(files.len());
        for f in files {
            // SEC-4: names come from the server. Names that are not valid UTF-8 cannot be
            // represented in a VPath and are skipped rather than mangled.
            let Ok(name) = f.filename.to_str() else { continue };
            if check_untrusted_name(name).is_err() {
                continue;
            }
            let Ok(path) = dir.join(name) else { continue };
            page.push(entry_from(path, &f.attrs));
        }
        // Resolve link targets of this page with the requests pipelined.
        let links: Vec<usize> =
            page.iter().enumerate().filter(|(_, e)| e.kind == EntryKind::Symlink).map(|(i, _)| i).collect();
        if !links.is_empty() {
            let remotes: Vec<String> = links.iter().map(|&i| inner.remote(&page[i].path)).collect();
            let targets: Vec<Option<String>> = futures::stream::iter(remotes)
                .map(|remote| async move { read_link(conn, &remote).await })
                .buffered(META_PIPELINE)
                .collect()
                .await;
            for (i, t) in links.into_iter().zip(targets) {
                page[i].link_target = t;
            }
        }
        for e in page {
            // Links are reported, never followed, so a link cycle cannot trap the walk.
            if e.kind == EntryKind::Dir {
                subdirs.push(e.path.clone());
            }
            batch.push(e);
            if batch.len() >= LIST_BATCH {
                tx.send(Ok(std::mem::take(&mut batch))).await.map_err(|_| gone())?;
            }
        }
    }
    handle.close(&what).await?;
    if !batch.is_empty() {
        tx.send(Ok(batch)).await.map_err(|_| gone())?;
    }
    Ok(subdirs)
}

async fn walk(inner: Arc<Inner>, root: VPath, recursive: bool, tx: tokio::sync::mpsc::Sender<Result<Vec<Entry>>>) {
    let result: Result<()> = async {
        let lease = inner.pool.meta().await?;
        let conn: &Arc<Conn> = &lease;
        let mut queue: VecDeque<VPath> = VecDeque::from([root]);
        let mut running = FuturesUnordered::new();
        loop {
            while running.len() < LIST_PARALLEL_DIRS
                && let Some(dir) = queue.pop_front()
            {
                running.push(list_dir(&inner, conn, dir, &tx));
            }
            match running.next().await {
                None => break,
                Some(found) => {
                    let subdirs = found?;
                    if recursive {
                        queue.extend(subdirs);
                    }
                }
            }
        }
        Ok(())
    }
    .await;
    if let Err(e) = result
        && e.kind != ErrorKind::Cancelled
    {
        let _ = tx.send(Err(e)).await;
    }
}

// ---------------------------------------------------------------- reading

struct ReadCtx {
    /// Keeps the pool slot counted as busy while the stream lives.
    _lease: Lease,
    handle: OpenHandle,
    what: String,
}

/// Read `len` bytes at `offset`; fewer only at end of file (second value `true`).
async fn read_chunk(ctx: Arc<ReadCtx>, offset: u64, len: u32) -> Result<(Bytes, bool)> {
    let conn = &ctx.handle.conn;
    let mut acc: Option<BytesMut> = None;
    let mut got: u32 = 0;
    loop {
        let reply = conn.sftp.read(ctx.handle.handle.clone(), offset + u64::from(got), len - got).await;
        let data = match reply {
            Ok(d) => d.data,
            Err(e) if is_status(&e, StatusCode::Eof) => Vec::new(),
            Err(e) => return Err(conn.fail(e, &ctx.what)),
        };
        if data.is_empty() {
            return Ok((acc.map(BytesMut::freeze).unwrap_or_default(), true));
        }
        let n = u32::try_from(data.len()).unwrap_or(u32::MAX);
        if n > len - got {
            return Err(Error::other(format!("{}: the server sent more data than requested", ctx.what)));
        }
        if got == 0 && n == len {
            return Ok((Bytes::from(data), false));
        }
        // A short answer is legal: ask for the rest of this chunk.
        acc.get_or_insert_with(|| BytesMut::with_capacity(len as usize)).extend_from_slice(&data);
        got += n;
        if got == len {
            return Ok((acc.map(BytesMut::freeze).unwrap_or_default(), false));
        }
    }
}

struct ReadState {
    ctx: Arc<ReadCtx>,
    next: u64,
    end: u64,
    delivered: u64,
    total: u64,
    /// The range is known to exist (pinned read): an early end of file is an error.
    must_fill: bool,
    chunk: u32,
    window: Window,
    inflight: FuturesOrdered<futures::future::BoxFuture<'static, Result<(Bytes, bool)>>>,
    done: bool,
    failure: Option<Error>,
}

fn read_stream(state: ReadState) -> ByteStream {
    futures::stream::unfold(state, |mut st| async move {
        loop {
            if let Some(e) = st.failure.take() {
                return Some((Err(e), st));
            }
            if st.done {
                return None;
            }
            // XFER-12: keep the window full of requests instead of one per round trip.
            while st.inflight.len() < st.window.requests() && st.next < st.end {
                let len = u32::try_from((st.end - st.next).min(u64::from(st.chunk))).unwrap_or(st.chunk);
                st.inflight.push_back(read_chunk(st.ctx.clone(), st.next, len).boxed());
                st.next += u64::from(len);
            }
            match st.inflight.next().await {
                None => {
                    st.done = true;
                }
                Some(Err(e)) => {
                    st.done = true;
                    st.inflight.clear();
                    return Some((Err(e), st));
                }
                Some(Ok((bytes, eof))) => {
                    st.delivered += bytes.len() as u64;
                    st.window.on_progress(bytes.len(), st.ctx.handle.conn.rtt(), Instant::now());
                    if eof {
                        st.done = true;
                        st.inflight.clear();
                        if st.must_fill && st.delivered < st.total {
                            st.failure = Some(Error::new(
                                ErrorKind::Changed,
                                format!("{}: the file became shorter while it was read", st.ctx.what),
                            ));
                        }
                    }
                    if !bytes.is_empty() {
                        return Some((Ok(bytes), st));
                    }
                }
            }
        }
    })
    .boxed()
}

// ---------------------------------------------------------------- writing

struct SftpWriter {
    inner: Arc<Inner>,
    final_path: VPath,
    final_remote: String,
    /// Where the bytes go until `finish`: the `.lspart` file, or the final name when `direct`.
    work_remote: String,
    work_name: String,
    direct: bool,
    overwrite: bool,
    mtime_ms: Option<i64>,
    /// One handle per pool slot, opened when that connection first writes.
    handles: Vec<tokio::sync::Mutex<Option<Arc<OpenHandle>>>>,
}

impl SftpWriter {
    fn what(&self) -> String {
        format!("writing {}", self.final_path)
    }

    async fn handle_for(&self, lease: &Lease) -> Result<Arc<OpenHandle>> {
        let mut slot = self.handles[lease.slot()].lock().await;
        if let Some(h) = slot.as_ref()
            && Arc::ptr_eq(&h.conn, &lease.conn)
            && h.conn.alive()
        {
            return Ok(h.clone());
        }
        // First write on this connection, or the connection was replaced: open
        // the existing file again, never truncating what other writers stored.
        let h = Arc::new(OpenHandle::open(&lease.conn, &self.work_remote, OpenFlags::WRITE, &self.what()).await?);
        *slot = Some(h.clone());
        Ok(h)
    }

    async fn take_handles(&self) -> Vec<Arc<OpenHandle>> {
        let mut out = Vec::new();
        for slot in &self.handles {
            if let Some(h) = slot.lock().await.take() {
                out.push(h);
            }
        }
        out
    }

    async fn remove_work_file(&self) {
        if let Ok(lease) = self.inner.pool.meta().await {
            let _ = lease.sftp.remove(self.work_remote.as_str()).await;
        }
    }

    async fn finish_inner(&self) -> Result<Entry> {
        let what = self.what();
        for h in self.take_handles().await {
            if h.conn.alive() {
                h.close(&what).await?;
            }
        }
        let lease = self.inner.pool.meta().await?;
        let conn: &Conn = &lease;
        if !self.direct && !self.overwrite && self.inner.exists_on(conn, &self.final_path).await? {
            return Err(Error::new(ErrorKind::AlreadyExists, format!("{} already exists", self.final_path)));
        }
        if let Some(ms) = self.mtime_ms {
            // Before the rename, so the file never shows under its final name with the wrong time.
            conn.sftp
                .setstat(self.work_remote.as_str(), mtime_attrs(ms)?)
                .await
                .map_err(|e| conn.fail(e, &format!("setting the time of {}", self.final_path)))?;
        }
        if !self.direct {
            self.inner
                .rename_on(
                    conn,
                    &self.work_remote,
                    &self.final_remote,
                    self.overwrite,
                    &format!("renaming {} into place", self.final_path),
                )
                .await?;
        }
        self.inner.lstat_on(conn, &self.final_path).await
    }
}

#[async_trait]
impl PartWriter for SftpWriter {
    fn layout(&self) -> WriteLayout {
        WriteLayout::Offset
    }

    async fn write_at(&self, offset: u64, data: Bytes) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        let what = self.what();
        // Parallel calls land on different connections (XFER-12).
        let lease = self.inner.pool.data().await?;
        let handle = self.handle_for(&lease).await?;
        let conn = &lease.conn;
        let chunk = conn.feats.write_len as usize;
        let mut inflight = FuturesUnordered::new();
        let mut sent = 0usize;
        loop {
            while inflight.len() < conn.upload_requests() && sent < data.len() {
                let end = (sent + chunk).min(data.len());
                let pending = conn
                    .sftp
                    .write_nowait(&handle.handle, offset + sent as u64, &data[sent..end])
                    .map_err(|e| conn.fail(e, &what))?;
                let n = end - sent;
                inflight.push(async move { pending.await.map(|_| n) });
                sent = end;
            }
            match inflight.next().await {
                None => return Ok(()),
                Some(Ok(n)) => conn.upload_progress(n),
                Some(Err(e)) => return Err(conn.fail(e, &what)),
            }
        }
    }

    async fn sync(&self) -> Result<()> {
        let what = format!("flushing {}", self.final_path);
        let mut open = Vec::new();
        for slot in &self.handles {
            if let Some(h) = slot.lock().await.as_ref() {
                open.push(h.clone());
            }
        }
        for h in open {
            // SAFE-2. Without `fsync@openssh.com` there is no way to ask; every write was at
            // least acknowledged by the server before `write_at` returned.
            if h.conn.feats.fsync && h.conn.alive() {
                h.conn.sftp.fsync(h.handle.clone()).await.map_err(|e| h.conn.fail(e, &what))?;
            }
        }
        Ok(())
    }

    fn resume_state(&self) -> Option<serde_json::Value> {
        Some(serde_json::json!({ "v": 1, "temp": self.work_name, "direct": self.direct }))
    }

    async fn finish(self: Box<Self>) -> Result<Entry> {
        match self.finish_inner().await {
            Ok(e) => Ok(e),
            Err(e) => {
                // The writer is consumed, so nobody else can clean up. Keep the partial file
                // only when a retry could still use it.
                if !self.direct && !e.is_retryable() {
                    self.remove_work_file().await;
                }
                Err(e)
            }
        }
    }

    async fn abort(self: Box<Self>, keep_partial: bool) -> Result<()> {
        for h in self.take_handles().await {
            if h.conn.alive() {
                let _ = h.close("closing").await;
            }
        }
        if keep_partial {
            return Ok(());
        }
        let lease = self.inner.pool.meta().await?;
        match lease.sftp.remove(self.work_remote.as_str()).await {
            Ok(_) => Ok(()),
            Err(e) if is_status(&e, StatusCode::NoSuchFile) => Ok(()),
            Err(e) => Err(lease.fail(e, &format!("removing the partial file of {}", self.final_path))),
        }
    }
}

// ---------------------------------------------------------------- backend

async fn delete_one(conn: Arc<Conn>, remote: String, path: VPath, is_dir: bool) -> Result<()> {
    if path.is_root() {
        return Err(Error::new(ErrorKind::InvalidPath, "refusing to delete the root folder"));
    }
    let r = if is_dir { conn.sftp.rmdir(remote.as_str()).await } else { conn.sftp.remove(remote.as_str()).await };
    r.map(|_| ()).map_err(|e| conn.fail(e, &format!("deleting {path}")))
}

/// `string from-handle, uint64 from-offset, uint64 length (0 = to end), string to-handle, uint64 to-offset`
/// (draft-ietf-secsh-filexfer-extensions-00 §7).
fn copy_data_request(from: &[u8], to: &[u8]) -> Result<Vec<u8>> {
    let mut v = Vec::with_capacity(from.len() + to.len() + 32);
    for (handle, tail) in [(from, 2usize), (to, 1)] {
        let len = u32::try_from(handle.len()).map_err(|_| Error::other("file handle too long"))?;
        v.extend_from_slice(&len.to_be_bytes());
        v.extend_from_slice(handle);
        for _ in 0..tail {
            v.extend_from_slice(&0u64.to_be_bytes());
        }
    }
    Ok(v)
}

#[async_trait]
impl Backend for SftpBackend {
    fn capabilities(&self) -> &Capabilities {
        &self.inner.caps
    }

    fn endpoint_id(&self) -> String {
        self.inner.endpoint_id.clone()
    }

    fn display_name(&self) -> String {
        self.inner.display_name.clone()
    }

    fn start_folder(&self) -> VPath {
        self.inner.start.clone()
    }

    async fn stat(&self, p: &VPath) -> Result<Entry> {
        let lease = self.inner.pool.meta().await?;
        match self.inner.lstat_on(&lease, p).await {
            // A read-only request is safe to repeat once on a fresh connection.
            Err(e) if e.kind == ErrorKind::Transient && !lease.alive() => {
                drop(lease);
                let lease = self.inner.pool.meta().await?;
                self.inner.lstat_on(&lease, p).await
            }
            other => other,
        }
    }

    fn list(&self, p: &VPath, recursive: bool) -> EntryStream {
        let inner = self.inner.clone();
        let root = p.clone();
        // Started on first poll, so calling `list` needs no runtime context.
        futures::stream::once(async move {
            let (tx, rx) = tokio::sync::mpsc::channel(4);
            tokio::spawn(walk(inner, root, recursive, tx));
            futures::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|item| (item, rx)) })
        })
        .flatten()
        .boxed()
    }

    async fn read_range(&self, p: &VPath, r: Range<u64>, pin: &VersionPin) -> Result<ByteStream> {
        let inner = &self.inner;
        let what = format!("reading {p}");
        let remote = inner.remote(p);
        let lease = inner.pool.data().await?;
        let pinned = !pin.is_empty();
        // The version check and the open travel together (pipelined).
        let (current, handle) = tokio::join!(
            async { if pinned { inner.lstat_on(&lease, p).await.map(Some) } else { Ok(None) } },
            OpenHandle::open(&lease, &remote, OpenFlags::READ, &what)
        );
        let current = current?;
        let handle = handle?;
        let mut end = r.end.max(r.start);
        if let Some(now) = &current {
            if !pin.matches(now) {
                return Err(Error::new(ErrorKind::Changed, format!("{p} changed on the server since it was examined")));
            }
            if now.kind == EntryKind::File {
                end = end.min(now.size.max(r.start));
            }
        }
        let chunk = lease.feats.read_len;
        let ctx = Arc::new(ReadCtx { _lease: lease, handle, what });
        Ok(read_stream(ReadState {
            ctx,
            next: r.start,
            end,
            delivered: 0,
            total: end - r.start,
            must_fill: current.is_some_and(|e| e.kind == EntryKind::File),
            chunk,
            window: Window::new(chunk),
            inflight: FuturesOrdered::new(),
            done: false,
            failure: None,
        }))
    }

    async fn begin_write(&self, p: &VPath, o: WriteOptions) -> Result<Box<dyn PartWriter>> {
        let inner = &self.inner;
        if p.is_root() {
            return Err(Error::new(ErrorKind::InvalidPath, "cannot write to the root folder itself"));
        }
        let what = format!("writing {p}");
        let lease = inner.pool.data().await?;
        if !o.overwrite && inner.exists_on(&lease, p).await? {
            return Err(Error::new(ErrorKind::AlreadyExists, format!("{p} already exists")));
        }
        let final_remote = inner.remote(p);

        // A resume names the partial file of the interrupted attempt. Only a name of
        // our own pattern, next to the target, is accepted from that state.
        let resumed: Option<(String, bool)> = o.resume.as_ref().and_then(|v| {
            let direct = v.get("direct").and_then(|d| d.as_bool()).unwrap_or(false);
            let temp = v.get("temp").and_then(|t| t.as_str())?;
            let ours = if direct {
                temp == p.name()
            } else {
                temp.strip_prefix(p.name()).is_some_and(|rest| rest.starts_with('.') && rest.ends_with(PART_SUFFIX))
                    && check_untrusted_name(temp).is_ok()
            };
            ours.then(|| (temp.to_string(), direct))
        });
        let (work_name, direct, flags) = match resumed {
            // No CREATE and no TRUNCATE: continue the file that is there.
            Some((name, direct)) => (name, direct, OpenFlags::WRITE),
            None if o.direct => {
                // With overwrite off, EXCLUDE makes the "must not exist" check atomic.
                let extra = if o.overwrite { OpenFlags::TRUNCATE } else { OpenFlags::EXCLUDE };
                (p.name().to_string(), true, OpenFlags::WRITE | OpenFlags::CREATE | extra)
            }
            None => (inner.temp_name(p.name()), false, OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::TRUNCATE),
        };
        let work_path = p.with_name(&work_name)?;
        let work_remote = inner.remote(&work_path);
        let handle = match OpenHandle::open(&lease, &work_remote, flags, &what).await {
            Ok(h) => h,
            Err(e)
                if e.kind == ErrorKind::NotFound && o.resume.is_some() && flags.bits() == OpenFlags::WRITE.bits() =>
            {
                // Offset writes cannot be recounted from the file, so starting a fresh file
                // here would leave holes where the caller believes data already is.
                return Err(Error::new(
                    ErrorKind::NotFound,
                    format!("the partial file {work_path} of an interrupted transfer is gone; restart the transfer"),
                ));
            }
            Err(e) => return Err(e),
        };
        let handles: Vec<tokio::sync::Mutex<Option<Arc<OpenHandle>>>> =
            (0..inner.pool.size()).map(|_| tokio::sync::Mutex::new(None)).collect();
        *handles[lease.slot()].lock().await = Some(Arc::new(handle));
        Ok(Box::new(SftpWriter {
            inner: inner.clone(),
            final_path: p.clone(),
            final_remote,
            work_remote,
            work_name,
            direct,
            overwrite: o.overwrite,
            mtime_ms: o.mtime_ms,
            handles,
        }))
    }

    async fn mkdir(&self, p: &VPath) -> Result<()> {
        if p.is_root() {
            return Ok(());
        }
        let lease = self.inner.pool.meta().await?;
        let conn: &Conn = &lease;
        let is_dir = |path: VPath| async move {
            // `stat` follows links: a link to a folder is good enough to put files in.
            conn.sftp.stat(self.inner.remote(&path).as_str()).await.map(|a| a.attrs.is_dir())
        };
        // Usually only the last component is missing.
        let first = match conn.sftp.mkdir(self.inner.remote(p).as_str(), FileAttributes::empty()).await {
            Ok(_) => return Ok(()),
            Err(e) => e,
        };
        match is_dir(p.clone()).await {
            Ok(true) => return Ok(()),
            Ok(false) => return Err(Error::new(ErrorKind::AlreadyExists, format!("{p} exists and is not a folder"))),
            Err(e) if is_status(&e, StatusCode::NoSuchFile) => {}
            Err(e) => return Err(conn.fail(e, &format!("creating folder {p}"))),
        }
        if p.depth() == 1 {
            return Err(conn.fail(first, &format!("creating folder {p}")));
        }
        // Create the missing ancestors from the top down.
        let mut cur = VPath::root();
        let mut last = Ok(());
        for comp in p.components() {
            cur = cur.join(comp)?;
            last = match conn.sftp.mkdir(self.inner.remote(&cur).as_str(), FileAttributes::empty()).await {
                Ok(_) => Ok(()),
                Err(e) => Err(e),
            };
        }
        match last {
            Ok(()) => Ok(()),
            // Someone else may have created it meanwhile.
            Err(e) => match is_dir(p.clone()).await {
                Ok(true) => Ok(()),
                _ => Err(conn.fail(e, &format!("creating folder {p}"))),
            },
        }
    }

    async fn delete(&self, items: &[DeleteItem]) -> Vec<Result<()>> {
        let lease = match self.inner.pool.meta().await {
            Ok(l) => l,
            Err(e) => return items.iter().map(|_| Err(e.clone())).collect(),
        };
        // Requests are pipelined; results come back in item order.
        let jobs: Vec<_> = items
            .iter()
            .map(|item| delete_one(lease.conn.clone(), self.inner.remote(&item.path), item.path.clone(), item.is_dir))
            .collect();
        futures::stream::iter(jobs).buffered(META_PIPELINE).collect().await
    }

    async fn native_rename(&self, from: &VPath, to: &VPath, overwrite: bool) -> Result<()> {
        if from.is_root() || to.is_root() {
            return Err(Error::new(ErrorKind::InvalidPath, "the root folder cannot be renamed"));
        }
        let lease = self.inner.pool.meta().await?;
        let conn: &Conn = &lease;
        // BE-3: without approval an existing target is never replaced. Servers differ in
        // what plain rename does to an existing target, so look first.
        if !overwrite && from != to && self.inner.exists_on(conn, to).await? {
            return Err(Error::new(ErrorKind::AlreadyExists, format!("{to} already exists")));
        }
        let what = format!("renaming {from} to {to}");
        self.inner.rename_on(conn, &self.inner.remote(from), &self.inner.remote(to), overwrite, &what).await
    }

    async fn server_copy(&self, from: &VPath, to: &VPath, pin: &VersionPin) -> Result<Entry> {
        let inner = &self.inner;
        let lease = inner.pool.data().await?;
        let conn: &Arc<Conn> = &lease;
        if !conn.feats.copy_data {
            return Err(Error::unsupported("server-side copy (the server does not offer copy-data)"));
        }
        if to.is_root() {
            return Err(Error::new(ErrorKind::InvalidPath, "cannot copy onto the root folder"));
        }
        let what = format!("copying {from} to {to}");
        let source = inner.lstat_on(conn, from).await?;
        if !pin.is_empty() && !pin.matches(&source) {
            return Err(Error::new(ErrorKind::Changed, format!("{from} changed on the server since it was examined")));
        }
        // SAFE-1: copy into a partial file, then rename into place.
        let temp = to.with_name(&inner.temp_name(to.name()))?;
        let temp_remote = inner.remote(&temp);
        let result: Result<()> = async {
            // Both handles must live on the same connection.
            let src = OpenHandle::open(conn, &inner.remote(from), OpenFlags::READ, &what).await?;
            let dst =
                OpenHandle::open(conn, &temp_remote, OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::TRUNCATE, &what)
                    .await?;
            let request = copy_data_request(src.handle.as_bytes(), dst.handle.as_bytes())?;
            match conn.sftp.extended("copy-data", request).await {
                Ok(Packet::Status(s)) if s.status_code == StatusCode::Ok => {}
                Ok(Packet::Status(s)) => return Err(conn.fail(s.into(), &what)),
                Ok(_) => return Err(Error::other(format!("{what}: unexpected reply from the server"))),
                Err(e) => return Err(conn.fail(e, &what)),
            }
            if conn.feats.fsync {
                conn.sftp.fsync(dst.handle.clone()).await.map_err(|e| conn.fail(e, &what))?;
            }
            src.close(&what).await?;
            dst.close(&what).await?;
            if let Some(ms) = source.mtime_ms {
                conn.sftp.setstat(temp_remote.as_str(), mtime_attrs(ms)?).await.map_err(|e| conn.fail(e, &what))?;
            }
            inner.rename_on(conn, &temp_remote, &inner.remote(to), true, &what).await
        }
        .await;
        if let Err(e) = result {
            if conn.alive() {
                let _ = conn.sftp.remove(temp_remote.as_str()).await;
            }
            return Err(e);
        }
        inner.lstat_on(conn, to).await
    }

    async fn set_mtime(&self, p: &VPath, mtime_ms: i64) -> Result<()> {
        let attrs = mtime_attrs(mtime_ms)?;
        let lease = self.inner.pool.meta().await?;
        lease
            .sftp
            .setstat(self.inner.remote(p).as_str(), attrs)
            .await
            .map(|_| ())
            .map_err(|e| lease.fail(e, &format!("setting the time of {p}")))
    }

    async fn free_space(&self, p: &VPath) -> Result<Option<u64>> {
        let lease = self.inner.pool.meta().await?;
        if !lease.feats.statvfs {
            return Ok(None);
        }
        let path: SftpString = self.inner.remote(p).as_str().into();
        match lease.sftp.statvfs(path).await {
            Ok(s) => Ok(Some(s.blocks_avail.saturating_mul(s.fragment_size))),
            // The folder may not exist yet; the caller only wants a best effort.
            Err(e) if is_status(&e, StatusCode::NoSuchFile) || is_status(&e, StatusCode::OpUnsupported) => Ok(None),
            Err(e) => Err(lease.fail(e, &format!("reading free space at {p}"))),
        }
    }

    async fn close(&self) {
        self.inner.pool.close().await;
    }
}
