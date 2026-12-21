//! In-memory backend with fault injection, used by engine and conformance tests.

pub mod conformance;
pub mod gate;

use async_trait::async_trait;
use bytes::Bytes;
use futures::StreamExt;
use ls_vfs::*;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Range;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Clone, Debug)]
struct Obj {
    data: Bytes,
    mtime_ms: Option<i64>,
    etag: String,
    meta: BTreeMap<String, String>,
    content_type: Option<String>,
}

/// Which write layout the backend exposes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemLayout {
    Offset,
    Parts,
    Sequential,
}

/// Faults and shaping. All fields may be changed while a test runs.
#[derive(Clone, Debug, Default)]
pub struct Faults {
    /// Fail each read stream after this many bytes, this many times.
    pub fail_read_after: Option<(u64, u32)>,
    /// Fail the next N `write_at` calls.
    pub fail_writes: u32,
    /// Fail the next N `begin_write` calls, listings and `stat` calls.
    pub fail_begins: u32,
    pub fail_lists: u32,
    pub fail_stats: u32,
    /// Fail the next N deletes.
    pub fail_deletes: u32,
    /// Fail the next N server copies / native renames.
    pub fail_copies: u32,
    pub fail_renames: u32,
    /// Kind used for injected failures.
    pub kind: Option<ErrorKind>,
    /// Per-connection speed limit in bytes/second. Read for every chunk, so
    /// a change takes effect on streams that are already open.
    pub per_conn_bps: Option<u64>,
    /// One speed limit in bytes/second shared by all read streams: a link or
    /// server that gives no more however many connections are open.
    pub total_bps: Option<u64>,
    /// More simultaneous reads than this get `Throttled`.
    pub max_conns: Option<usize>,
    /// Added to every metadata call.
    pub latency: Option<Duration>,
    /// End read streams early without an error (truncated body).
    pub truncate_reads_at: Option<u64>,
    /// Abort the process-equivalent: panic at this operation count (crash tests).
    pub crash_at_op: Option<u64>,
}

#[derive(Default, Debug)]
pub struct Counters {
    pub reads: AtomicU64,
    pub bytes_read: AtomicU64,
    pub bytes_written: AtomicU64,
    pub writes: AtomicU64,
    pub deletes: AtomicU64,
    /// Calls to `delete`, each of which may carry a batch.
    pub delete_calls: AtomicU64,
    pub copies: AtomicU64,
    pub renames: AtomicU64,
    pub lists: AtomicU64,
    pub stats: AtomicU64,
    pub ops: AtomicU64,
    pub peak_conns: AtomicUsize,
}

struct Upload {
    path: VPath,
    buf: Vec<u8>,
    done: Vec<Range<u64>>,
    opts: WriteOptions,
    seq_pos: u64,
}

struct Inner {
    id: String,
    caps: Mutex<Capabilities>,
    layout: Mutex<MemLayout>,
    objs: Mutex<BTreeMap<VPath, Obj>>,
    dirs: Mutex<BTreeSet<VPath>>,
    uploads: Mutex<HashMap<u64, Upload>>,
    next: AtomicU64,
    faults: Mutex<Faults>,
    counters: Counters,
    conns: AtomicUsize,
    part_size: AtomicU64,
    locked: Mutex<BTreeSet<VPath>>,
    /// When the shared speed limit lets the next chunk through.
    shared_next: Mutex<Option<tokio::time::Instant>>,
}

#[derive(Clone)]
pub struct MemBackend(Arc<Inner>);

/// Signals an injected crash; tests catch it with `catch_unwind` or by
/// checking the returned error.
pub const CRASH: &str = "injected crash";

impl MemBackend {
    fn with(id: &str, caps: Capabilities, layout: MemLayout) -> Self {
        Self(Arc::new(Inner {
            id: id.to_string(),
            caps: Mutex::new(caps),
            layout: Mutex::new(layout),
            objs: Default::default(),
            dirs: Default::default(),
            uploads: Default::default(),
            next: AtomicU64::new(1),
            faults: Default::default(),
            counters: Default::default(),
            conns: AtomicUsize::new(0),
            part_size: AtomicU64::new(0),
            locked: Default::default(),
            shared_next: Default::default(),
        }))
    }
    /// Behaves like a POSIX filesystem: native rename, offset writes.
    pub fn posix(id: &str) -> Self {
        let mut c = Capabilities::minimal();
        c.rename = RenameSupport::Atomic;
        c.rename_overwrites = true;
        c.range_read = true;
        c.parallel_write = ParallelWrite::Offset;
        c.set_mtime = MtimeSupport::Native;
        c.max_connections_hint = 16;
        c.server_copy = Some(CopyLimits { max_single: None, multipart_copy: false });
        Self::with(id, c, MemLayout::Offset)
    }
    /// Behaves like S3: no rename, server copy, multipart, no real folders.
    pub fn object_store(id: &str) -> Self {
        let mut c = Capabilities::minimal();
        c.range_read = true;
        c.server_copy = Some(CopyLimits { max_single: Some(5 << 30), multipart_copy: true });
        c.parallel_write =
            ParallelWrite::Multipart(PartLimits { min_part: 1024, max_part: 1 << 30, max_parts: 10_000, align: 0 });
        c.real_directories = false;
        c.set_mtime = MtimeSupport::Metadata;
        c.atomic_put = true;
        c.name_rules = NameRules::Object;
        c.delete_batch = 1000;
        c.max_connections_hint = 16;
        Self::with(id, c, MemLayout::Parts)
    }
    /// Behaves like native Storj: per-object server-side move.
    pub fn storj_like(id: &str) -> Self {
        let b = Self::object_store(id);
        {
            let mut c = b.0.caps.lock().unwrap();
            c.rename = RenameSupport::PerObject;
            c.rename_overwrites = true;
            c.server_copy = Some(CopyLimits { max_single: None, multipart_copy: false });
        }
        b
    }
    /// Behaves like plain HTTP: ranged reads only.
    pub fn http_like(id: &str) -> Self {
        let mut c = Capabilities::minimal();
        c.range_read = true;
        c.browse = false;
        c.writable = false;
        c.max_connections_hint = 16;
        Self::with(id, c, MemLayout::Sequential)
    }
    /// Behaves like FTP: native rename, one sequential stream for writes.
    pub fn ftp_like(id: &str) -> Self {
        let mut c = Capabilities::minimal();
        c.rename = RenameSupport::Atomic;
        c.range_read = true;
        c.set_mtime = MtimeSupport::Native;
        c.max_connections_hint = 4;
        Self::with(id, c, MemLayout::Sequential)
    }

    pub fn caps_mut(&self, f: impl FnOnce(&mut Capabilities)) {
        f(&mut self.0.caps.lock().unwrap());
        // `capabilities()` hands out a leaked snapshot; refresh it.
    }
    pub fn faults(&self, f: impl FnOnce(&mut Faults)) {
        f(&mut self.0.faults.lock().unwrap());
    }
    pub fn counters(&self) -> &Counters {
        &self.0.counters
    }
    pub fn put(&self, path: &str, data: impl Into<Bytes>) {
        self.put_at(path, data, Some(1_700_000_000_000));
    }
    pub fn put_at(&self, path: &str, data: impl Into<Bytes>, mtime_ms: Option<i64>) {
        let p = VPath::parse(path).unwrap();
        self.mkparents(&p);
        let n = self.0.next.fetch_add(1, Ordering::Relaxed);
        self.0.objs.lock().unwrap().insert(
            p,
            Obj {
                data: data.into(),
                mtime_ms,
                etag: format!("\"e{n}\""),
                meta: Default::default(),
                content_type: None,
            },
        );
    }
    pub fn get(&self, path: &str) -> Option<Bytes> {
        self.0.objs.lock().unwrap().get(&VPath::parse(path).unwrap()).map(|o| o.data.clone())
    }
    pub fn exists(&self, path: &str) -> bool {
        let p = VPath::parse(path).unwrap();
        self.0.objs.lock().unwrap().contains_key(&p) || self.0.dirs.lock().unwrap().contains(&p)
    }
    pub fn paths(&self) -> Vec<String> {
        self.0.objs.lock().unwrap().keys().map(|k| k.as_str().to_string()).collect()
    }
    /// Snapshot of all objects, for whole-tree comparisons.
    pub fn tree(&self) -> BTreeMap<String, Bytes> {
        self.0.objs.lock().unwrap().iter().map(|(k, v)| (k.as_str().to_string(), v.data.clone())).collect()
    }
    pub fn remove(&self, path: &str) {
        self.0.objs.lock().unwrap().remove(&VPath::parse(path).unwrap());
    }
    pub fn lock_object(&self, path: &str) {
        self.0.locked.lock().unwrap().insert(VPath::parse(path).unwrap());
    }
    pub fn pending_uploads(&self) -> usize {
        self.0.uploads.lock().unwrap().len()
    }
    pub fn set_part_size(&self, n: u64) {
        self.0.part_size.store(n, Ordering::Relaxed);
    }
    pub fn arc(&self) -> DynBackend {
        Arc::new(self.clone())
    }

    fn mkparents(&self, p: &VPath) {
        if !self.0.caps.lock().unwrap().real_directories {
            return;
        }
        let mut d = self.0.dirs.lock().unwrap();
        let mut cur = p.parent();
        while let Some(c) = cur {
            if c.is_root() {
                break;
            }
            d.insert(c.clone());
            cur = c.parent();
        }
    }

    fn list_sync(&self, p: &VPath, recursive: bool) -> Result<Vec<Entry>> {
        let me = self;
        let mut out: BTreeMap<VPath, Entry> = BTreeMap::new();
        {
            let objs = me.0.objs.lock().unwrap();
            for (k, o) in objs.iter() {
                let Some(rel) = k.strip_prefix(p) else {
                    continue;
                };
                if rel.is_root() {
                    continue;
                }
                if recursive {
                    out.insert(k.clone(), me.entry(k, o));
                    let mut cur = k.parent();
                    while let Some(c) = cur {
                        if &c == p || c.is_root() {
                            break;
                        }
                        out.entry(c.clone()).or_insert_with(|| Entry::dir(c.clone()));
                        cur = c.parent();
                    }
                } else if rel.depth() == 1 {
                    out.insert(k.clone(), me.entry(k, o));
                } else {
                    let d = p.join(rel.components().next().unwrap())?;
                    out.entry(d.clone()).or_insert_with(|| Entry::dir(d));
                }
            }
            for d in me.0.dirs.lock().unwrap().iter() {
                let Some(rel) = d.strip_prefix(p) else {
                    continue;
                };
                if rel.is_root() {
                    continue;
                }
                if recursive || rel.depth() == 1 {
                    out.entry(d.clone()).or_insert_with(|| Entry::dir(d.clone()));
                }
            }
        }
        if out.is_empty() && !me.is_dir(p) {
            return Err(Error::not_found(p));
        }
        Ok(out.into_values().collect())
    }

    fn op(&self) -> Result<()> {
        let n = self.0.counters.ops.fetch_add(1, Ordering::Relaxed) + 1;
        if self.0.faults.lock().unwrap().crash_at_op == Some(n) {
            return Err(Error::other(CRASH));
        }
        Ok(())
    }
    async fn lag(&self) {
        let l = self.0.faults.lock().unwrap().latency;
        if let Some(l) = l {
            tokio::time::sleep(l).await;
        }
    }
    fn injected(&self, counter: impl FnOnce(&mut Faults) -> &mut u32, what: &str) -> Result<()> {
        let mut f = self.0.faults.lock().unwrap();
        let kind = f.kind.unwrap_or(ErrorKind::Transient);
        let c = counter(&mut f);
        if *c > 0 {
            *c -= 1;
            return Err(Error::new(kind, format!("injected {what} failure")));
        }
        Ok(())
    }
    fn entry(&self, p: &VPath, o: &Obj) -> Entry {
        let mut e = Entry::file(p.clone(), o.data.len() as u64);
        e.mtime_ms = o.mtime_ms;
        e.etag = Some(o.etag.clone());
        e.metadata = o.meta.clone();
        e.content_type = o.content_type.clone();
        e
    }
    fn is_dir(&self, p: &VPath) -> bool {
        if p.is_root() || self.0.dirs.lock().unwrap().contains(p) {
            return true;
        }
        let prefix = p.as_prefix();
        self.0
            .objs
            .lock()
            .unwrap()
            .range(VPath::parse(&prefix).unwrap()..)
            .next()
            .is_some_and(|(k, _)| k.as_str().starts_with(&prefix))
    }
}

struct ConnGuard(Arc<Inner>);
impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.0.conns.fetch_sub(1, Ordering::Relaxed);
    }
}

#[async_trait]
impl Backend for MemBackend {
    fn capabilities(&self) -> &Capabilities {
        // Tests mutate capabilities rarely; leak a snapshot per call site.
        Box::leak(Box::new(self.0.caps.lock().unwrap().clone()))
    }
    fn endpoint_id(&self) -> String {
        format!("mem:{}", self.0.id)
    }
    fn display_name(&self) -> String {
        format!("mem://{}", self.0.id)
    }

    async fn stat(&self, p: &VPath) -> Result<Entry> {
        self.op()?;
        self.lag().await;
        self.0.counters.stats.fetch_add(1, Ordering::Relaxed);
        self.injected(|f| &mut f.fail_stats, "stat")?;
        if let Some(o) = self.0.objs.lock().unwrap().get(p) {
            return Ok(self.entry(p, o));
        }
        if self.is_dir(p) {
            return Ok(Entry::dir(p.clone()));
        }
        Err(Error::not_found(p))
    }

    async fn stat_object(&self, p: &VPath) -> Result<Option<Entry>> {
        if self.0.caps.lock().unwrap().real_directories {
            return ls_vfs::stat_opt(self, p).await;
        }
        // An object store: a prefix of other keys is not in the way of an object.
        self.op()?;
        self.lag().await;
        self.0.counters.stats.fetch_add(1, Ordering::Relaxed);
        Ok(self.0.objs.lock().unwrap().get(p).map(|o| self.entry(p, o)))
    }

    fn list(&self, p: &VPath, recursive: bool) -> EntryStream {
        self.0.counters.lists.fetch_add(1, Ordering::Relaxed);
        let me = self.clone();
        let p = p.clone();
        async_stream::try_stream! {
            me.op()?;
            me.lag().await;
            me.injected(|f| &mut f.fail_lists, "list")?;
            let all = me.list_sync(&p, recursive)?;
            for chunk in all.chunks(500) {
                yield chunk.to_vec();
            }
        }
        .boxed()
    }

    async fn read_range(&self, p: &VPath, r: Range<u64>, pin: &VersionPin) -> Result<ByteStream> {
        self.op()?;
        self.lag().await;
        let o = self.0.objs.lock().unwrap().get(p).cloned().ok_or_else(|| Error::not_found(p))?;
        if !pin.is_empty() && !pin.matches(&self.entry(p, &o)) {
            return Err(Error::new(ErrorKind::Changed, format!("{p} changed on the server")));
        }
        if !self.0.caps.lock().unwrap().range_read && r.start != 0 {
            return Err(Error::new(ErrorKind::RangeNotSupported, "ranges not supported"));
        }
        let f = self.0.faults.lock().unwrap().clone();
        let live = self.0.conns.fetch_add(1, Ordering::Relaxed) + 1;
        let guard = ConnGuard(self.0.clone());
        self.0.counters.peak_conns.fetch_max(live, Ordering::Relaxed);
        if f.max_conns.is_some_and(|m| live > m) {
            return Err(Error::new(ErrorKind::Throttled, "too many connections"));
        }
        self.0.counters.reads.fetch_add(1, Ordering::Relaxed);
        let fail_at = {
            let mut fl = self.0.faults.lock().unwrap();
            match fl.fail_read_after {
                Some((at, n)) if n > 0 => {
                    fl.fail_read_after = Some((at, n - 1));
                    Some(at)
                }
                _ => None,
            }
        };
        let kind = f.kind.unwrap_or(ErrorKind::Transient);
        let end = r.end.min(o.data.len() as u64);
        let start = r.start.min(end);
        let data = o.data.slice(start as usize..end as usize);
        let inner = self.0.clone();
        let chunk = 16 * 1024usize;
        Ok(async_stream::stream! {
            let _g = guard;
            let mut sent = 0u64;
            let mut off = 0usize;
            while off < data.len() {
                let n = chunk.min(data.len() - off);
                if let Some(at) = fail_at
                    && sent + n as u64 > at {
                        yield Err(Error::new(kind, "injected read failure"));
                        return;
                    }
                if let Some(t) = f.truncate_reads_at
                    && start + sent >= t { return; }
                let (per_conn, total) = {
                    let live = inner.faults.lock().unwrap();
                    (live.per_conn_bps, live.total_bps)
                };
                if let Some(bps) = per_conn {
                    tokio::time::sleep(Duration::from_secs_f64(n as f64 / bps as f64)).await;
                }
                if let Some(bps) = total {
                    let until = {
                        let mut next = inner.shared_next.lock().unwrap();
                        let now = tokio::time::Instant::now();
                        let at = next.map_or(now, |t| t.max(now)) + Duration::from_secs_f64(n as f64 / bps as f64);
                        *next = Some(at);
                        at
                    };
                    tokio::time::sleep_until(until).await;
                }
                inner.counters.bytes_read.fetch_add(n as u64, Ordering::Relaxed);
                yield Ok(data.slice(off..off + n));
                off += n;
                sent += n as u64;
            }
        }
        .boxed())
    }

    async fn begin_write(&self, p: &VPath, o: WriteOptions) -> Result<Box<dyn PartWriter>> {
        self.op()?;
        self.lag().await;
        self.injected(|f| &mut f.fail_begins, "begin_write")?;
        if !o.overwrite && self.0.objs.lock().unwrap().contains_key(p) {
            return Err(Error::new(ErrorKind::AlreadyExists, format!("{p} already exists")));
        }
        let layout = *self.0.layout.lock().unwrap();
        let resume_id = o.resume.as_ref().and_then(|v| v.get("id")).and_then(|v| v.as_u64());
        let id = match resume_id.filter(|i| self.0.uploads.lock().unwrap().contains_key(i)) {
            Some(i) => i,
            None => {
                let i = self.0.next.fetch_add(1, Ordering::Relaxed);
                let size = o.size.unwrap_or(0) as usize;
                self.0.uploads.lock().unwrap().insert(
                    i,
                    Upload { path: p.clone(), buf: vec![0; size], done: vec![], opts: o.clone(), seq_pos: 0 },
                );
                i
            }
        };
        let ps = match self.0.part_size.load(Ordering::Relaxed) {
            0 => o.part_size.unwrap_or(8 * 1024),
            n => n,
        };
        Ok(Box::new(MemWriter { b: self.clone(), id, layout, part_size: ps }))
    }

    async fn mkdir(&self, p: &VPath) -> Result<()> {
        self.op()?;
        if self.0.objs.lock().unwrap().contains_key(p) {
            return Err(Error::new(ErrorKind::AlreadyExists, "a file is in the way"));
        }
        if self.0.caps.lock().unwrap().real_directories {
            self.0.dirs.lock().unwrap().insert(p.clone());
            self.mkparents(p);
        } else {
            // VFS-1: zero-byte marker.
            self.0.dirs.lock().unwrap().insert(p.clone());
        }
        Ok(())
    }

    async fn delete(&self, items: &[DeleteItem]) -> Vec<Result<()>> {
        self.0.counters.delete_calls.fetch_add(1, Ordering::Relaxed);
        let mut out = Vec::with_capacity(items.len());
        for it in items {
            let r: Result<()> = (|| {
                self.op()?;
                self.injected(|f| &mut f.fail_deletes, "delete")?;
                if self.0.locked.lock().unwrap().contains(&it.path) {
                    return Err(Error::new(ErrorKind::Locked, format!("{} is under retention", it.path)));
                }
                self.0.counters.deletes.fetch_add(1, Ordering::Relaxed);
                if it.is_dir {
                    let prefix = it.path.as_prefix();
                    let has_children = self.0.objs.lock().unwrap().keys().any(|k| k.as_str().starts_with(&prefix))
                        || self.0.dirs.lock().unwrap().iter().any(|k| k.as_str().starts_with(&prefix));
                    if has_children {
                        return Err(Error::other(format!("folder not empty: {}", it.path)));
                    }
                    self.0.dirs.lock().unwrap().remove(&it.path);
                    Ok(())
                } else if self.0.objs.lock().unwrap().remove(&it.path).is_some() {
                    Ok(())
                } else {
                    Err(Error::not_found(&it.path))
                }
            })();
            out.push(r);
        }
        out
    }

    async fn native_rename(&self, from: &VPath, to: &VPath, overwrite: bool) -> Result<()> {
        self.op()?;
        self.lag().await;
        let caps = self.0.caps.lock().unwrap().clone();
        if caps.rename == RenameSupport::None {
            return Err(Error::unsupported("rename"));
        }
        self.injected(|f| &mut f.fail_renames, "rename")?;
        self.0.counters.renames.fetch_add(1, Ordering::Relaxed);
        let mut objs = self.0.objs.lock().unwrap();
        if objs.contains_key(from) {
            if !overwrite && objs.contains_key(to) {
                return Err(Error::new(ErrorKind::AlreadyExists, format!("{to} already exists")));
            }
            let o = objs.remove(from).unwrap();
            objs.insert(to.clone(), o);
            drop(objs);
            self.mkparents(to);
            return Ok(());
        }
        if caps.rename != RenameSupport::Atomic {
            return Err(Error::not_found(from));
        }
        // Folder rename.
        let prefix = from.as_prefix();
        let keys: Vec<VPath> = objs.keys().filter(|k| k.as_str().starts_with(&prefix)).cloned().collect();
        let mut dirs = self.0.dirs.lock().unwrap();
        let dkeys: Vec<VPath> =
            dirs.iter().filter(|k| *k == from || k.as_str().starts_with(&prefix)).cloned().collect();
        if keys.is_empty() && dkeys.is_empty() {
            return Err(Error::not_found(from));
        }
        for k in keys {
            let o = objs.remove(&k).unwrap();
            objs.insert(to.join_path(&k.strip_prefix(from).unwrap()), o);
        }
        for k in dkeys {
            dirs.remove(&k);
            dirs.insert(to.join_path(&k.strip_prefix(from).unwrap()));
        }
        Ok(())
    }

    async fn server_copy(&self, from: &VPath, to: &VPath, pin: &VersionPin) -> Result<Entry> {
        self.op()?;
        self.lag().await;
        if self.0.caps.lock().unwrap().server_copy.is_none() {
            return Err(Error::unsupported("server-side copy"));
        }
        self.injected(|f| &mut f.fail_copies, "copy")?;
        self.0.counters.copies.fetch_add(1, Ordering::Relaxed);
        let mut objs = self.0.objs.lock().unwrap();
        let mut o = objs.get(from).cloned().ok_or_else(|| Error::not_found(from))?;
        if !pin.is_empty() && !pin.matches(&self.entry(from, &o)) {
            return Err(Error::new(ErrorKind::Changed, format!("{from} changed on the server")));
        }
        o.etag = format!("\"e{}\"", self.0.next.fetch_add(1, Ordering::Relaxed));
        let e = self.entry(to, &o);
        objs.insert(to.clone(), o);
        drop(objs);
        self.mkparents(to);
        Ok(e)
    }

    async fn set_mtime(&self, p: &VPath, mtime_ms: i64) -> Result<()> {
        let mut objs = self.0.objs.lock().unwrap();
        let o = objs.get_mut(p).ok_or_else(|| Error::not_found(p))?;
        o.mtime_ms = Some(mtime_ms);
        Ok(())
    }

    async fn delete_blocked(&self, p: &VPath) -> Result<bool> {
        Ok(self.0.locked.lock().unwrap().contains(p))
    }

    async fn list_abandoned_uploads(&self) -> Result<Vec<AbandonedUpload>> {
        Ok(self
            .0
            .uploads
            .lock()
            .unwrap()
            .iter()
            .map(|(id, u)| AbandonedUpload { path: u.path.clone(), upload_id: id.to_string(), started_ms: None })
            .collect())
    }
    async fn abort_abandoned_upload(&self, u: &AbandonedUpload) -> Result<()> {
        if let Ok(id) = u.upload_id.parse::<u64>() {
            self.0.uploads.lock().unwrap().remove(&id);
        }
        Ok(())
    }
}

struct MemWriter {
    b: MemBackend,
    id: u64,
    layout: MemLayout,
    part_size: u64,
}

#[async_trait]
impl PartWriter for MemWriter {
    fn layout(&self) -> WriteLayout {
        match self.layout {
            MemLayout::Offset => WriteLayout::Offset,
            MemLayout::Parts => WriteLayout::Parts { part_size: self.part_size },
            MemLayout::Sequential => {
                let start = self.b.0.uploads.lock().unwrap().get(&self.id).map(|u| u.seq_pos).unwrap_or(0);
                WriteLayout::Sequential { start }
            }
        }
    }
    async fn write_at(&self, offset: u64, data: Bytes) -> Result<()> {
        self.b.op()?;
        self.b.injected(|f| &mut f.fail_writes, "write")?;
        self.b.0.counters.writes.fetch_add(1, Ordering::Relaxed);
        self.b.0.counters.bytes_written.fetch_add(data.len() as u64, Ordering::Relaxed);
        let mut ups = self.b.0.uploads.lock().unwrap();
        let u = ups.get_mut(&self.id).ok_or_else(|| Error::other("upload vanished"))?;
        match self.layout {
            MemLayout::Parts => {
                if !offset.is_multiple_of(self.part_size) {
                    return Err(Error::other(format!("part offset {offset} is not aligned to {}", self.part_size)));
                }
            }
            MemLayout::Sequential => {
                if offset != u.seq_pos {
                    return Err(Error::other(format!("sequential writer got offset {offset}, expected {}", u.seq_pos)));
                }
                u.seq_pos += data.len() as u64;
            }
            MemLayout::Offset => {}
        }
        let end = offset as usize + data.len();
        if u.buf.len() < end {
            u.buf.resize(end, 0);
        }
        u.buf[offset as usize..end].copy_from_slice(&data);
        u.done.push(offset..end as u64);
        Ok(())
    }
    async fn sync(&self) -> Result<()> {
        Ok(())
    }
    fn resume_state(&self) -> Option<serde_json::Value> {
        Some(serde_json::json!({ "id": self.id }))
    }
    fn completed(&self) -> Vec<Range<u64>> {
        self.b.0.uploads.lock().unwrap().get(&self.id).map(|u| u.done.clone()).unwrap_or_default()
    }
    async fn finish(self: Box<Self>) -> Result<Entry> {
        self.b.op()?;
        let u = self.b.0.uploads.lock().unwrap().remove(&self.id).ok_or_else(|| Error::other("upload vanished"))?;
        if !u.opts.overwrite && self.b.0.objs.lock().unwrap().contains_key(&u.path) {
            return Err(Error::new(ErrorKind::AlreadyExists, format!("{} already exists", u.path)));
        }
        let n = self.b.0.next.fetch_add(1, Ordering::Relaxed);
        let o = Obj {
            data: Bytes::from(u.buf),
            mtime_ms: u.opts.mtime_ms.or(Some(1_800_000_000_000)),
            etag: format!("\"e{n}\""),
            meta: u.opts.metadata.clone(),
            content_type: u.opts.content_type.clone(),
        };
        let e = self.b.entry(&u.path, &o);
        self.b.mkparents(&u.path);
        self.b.0.objs.lock().unwrap().insert(u.path.clone(), o);
        Ok(e)
    }
    async fn abort(self: Box<Self>, keep_partial: bool) -> Result<()> {
        if !keep_partial {
            self.b.0.uploads.lock().unwrap().remove(&self.id);
        }
        Ok(())
    }
}

/// Deterministic pseudo-random bytes for test payloads.
pub fn payload(len: usize, seed: u64) -> Bytes {
    let mut v = Vec::with_capacity(len);
    let mut x = seed.wrapping_mul(0x9E3779B97F4A7C15) | 1;
    while v.len() < len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        v.extend_from_slice(&x.to_le_bytes());
    }
    v.truncate(len);
    Bytes::from(v)
}

pub fn vp(s: &str) -> VPath {
    VPath::parse(s).unwrap()
}
