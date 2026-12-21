//! Executes one file transfer between two backends (spec §5).

use crate::hash::{hash_object, server_checksum};
use crate::limit::Limiter;
use crate::planner::{Planner, PlannerConfig, SegId, choose_part_size, normalize};
use bytes::{Bytes, BytesMut};
use futures::StreamExt;
use ls_vfs::{
    ChecksumKind, DynBackend, Entry, Error, ErrorKind, ParallelWrite, PartWriter, Result, VPath, VersionPin,
    WriteLayout, WriteOptions,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
// The tokio clock, so that tests can run the controller on virtual time.
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// How the bytes were moved (spec §5.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Strategy {
    /// Reflink, kernel copy or provider-side copy: no bytes through the client.
    ServerCopy,
    Segmented,
    MultipartParts,
    SingleStream,
}

/// What was actually checked after the transfer (SAFE-5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum VerifyLevel {
    SizeOnly,
    Checksum,
    ReadBack,
}

impl VerifyLevel {
    pub fn label(self) -> &'static str {
        match self {
            VerifyLevel::SizeOnly => "size only",
            VerifyLevel::Checksum => "checksum",
            VerifyLevel::ReadBack => "read back",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum VerifyMode {
    /// Size always; checksum when both sides can provide one cheaply.
    #[default]
    Auto,
    /// Size only, skip checksums.
    Fast,
    /// Read source and destination back and compare hashes (SAFE-4).
    ReadBack,
}

/// Everything needed to continue an interrupted transfer.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ResumeState {
    pub pin: VersionPin,
    pub size: u64,
    pub completed: Vec<Range<u64>>,
    pub writer: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SegmentView {
    pub range: Range<u64>,
    pub active: bool,
    pub rate_bps: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Progress {
    pub bytes_done: u64,
    pub size: u64,
    pub rate_bps: f64,
    pub connections: usize,
    pub strategy: Strategy,
    /// Why this strategy was chosen (UI-8).
    #[serde(default)]
    pub why: String,
    /// Remaining segments, for the segment map (UI-8).
    pub segments: Vec<SegmentView>,
    pub phase: Phase,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Phase {
    Transferring,
    Verifying,
    Finishing,
}

pub trait ProgressSink: Send + Sync {
    /// Called at most ~10 times per second (ARCH-3).
    fn progress(&self, _p: &Progress) {}
    /// Called after the writer has synced: `state` is safe to persist (SAFE-2).
    fn checkpoint(&self, _state: &ResumeState) {}
}

pub struct NoSink;
impl ProgressSink for NoSink {}

#[derive(Clone)]
pub struct TransferOptions {
    /// Files at or below this size use a single stream (default 16 MiB).
    pub segment_threshold: u64,
    pub initial_connections: usize,
    pub max_connections: usize,
    pub min_split: u64,
    pub verify: VerifyMode,
    pub overwrite: bool,
    /// Write to the final name instead of a temp name (SAFE-1 opt-out).
    pub direct: bool,
    pub limiter: Limiter,
    pub cancel: CancellationToken,
    pub resume: Option<ResumeState>,
    pub max_retries: u32,
    /// Shared cap on buffered part memory (XFER-23).
    pub memory: MemoryBudget,
    pub part_size: Option<u64>,
    /// Keep the partial file / upload when cancelled so it can resume.
    pub keep_partial_on_cancel: bool,
    /// Set while a transfer runs to turn the next cancellation into a real
    /// cancel: the partial file / upload is removed instead of kept.
    pub discard: Arc<std::sync::atomic::AtomicBool>,
    /// No data for this long counts as a transient failure.
    pub stall_timeout: Duration,
    pub preserve_mtime: bool,
    pub retry_base_delay: Duration,
}

/// Cap on memory held in part buffers (XFER-23). Default 512 MiB.
#[derive(Clone)]
pub struct MemoryBudget {
    sem: Arc<Semaphore>,
    total: u32,
}
const MEM_PERMIT: u64 = 64 * 1024;
impl MemoryBudget {
    pub fn new(bytes: u64) -> Self {
        let total = (bytes / MEM_PERMIT).clamp(1, 1 << 24) as u32;
        Self { sem: Arc::new(Semaphore::new(total as usize)), total }
    }
    /// Permits for a buffer of `len` bytes; never more than the whole budget,
    /// so one oversized part waits for exclusive use instead of forever.
    fn permits_for(&self, len: u64) -> u32 {
        (len.div_ceil(MEM_PERMIT).max(1)).min(self.total as u64) as u32
    }
}
impl Default for MemoryBudget {
    fn default() -> Self {
        Self::new(512 << 20)
    }
}

impl Default for TransferOptions {
    fn default() -> Self {
        Self {
            segment_threshold: 16 << 20,
            initial_connections: 4,
            max_connections: 16,
            min_split: 1 << 20,
            verify: VerifyMode::Auto,
            overwrite: true,
            direct: false,
            limiter: Limiter::none(),
            cancel: CancellationToken::new(),
            resume: None,
            max_retries: 5,
            memory: MemoryBudget::default(),
            part_size: None,
            keep_partial_on_cancel: true,
            discard: Default::default(),
            stall_timeout: Duration::from_secs(60),
            preserve_mtime: true,
            retry_base_delay: Duration::from_millis(500),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TransferOutcome {
    pub entry: Entry,
    pub strategy: Strategy,
    /// Plain-language reason the strategy was chosen (UI-8).
    pub why: String,
    pub verified: VerifyLevel,
    pub bytes_transferred: u64,
    pub connections_peak: usize,
    pub seconds: f64,
}

pub struct TransferSpec {
    pub src: DynBackend,
    pub src_path: VPath,
    pub dst: DynBackend,
    pub dst_path: VPath,
    /// Result of an earlier `stat`, to save a round trip.
    pub src_entry: Option<Entry>,
}

/// Transfer one file. On error the partial destination is kept when the error
/// is retryable/cancelled and `keep_partial_on_cancel` is set; the latest
/// checkpoint handed to `sink` can then be passed back as `opts.resume`.
pub async fn transfer_file(
    spec: &TransferSpec,
    opts: &TransferOptions,
    sink: Arc<dyn ProgressSink>,
) -> Result<TransferOutcome> {
    let started = Instant::now();
    let src_entry = match &spec.src_entry {
        Some(e) => e.clone(),
        None => first_contact(opts, || spec.src.stat(&spec.src_path)).await?,
    };
    if src_entry.is_dir() {
        return Err(Error::new(ErrorKind::InvalidPath, format!("{} is a folder", spec.src_path)));
    }
    // Some sources (chunked HTTP) cannot say how big the file is.
    let size_known = !src_entry.metadata.contains_key(ls_vfs::META_SIZE_UNKNOWN);
    let size = if size_known { src_entry.size } else { u64::MAX };
    let mut pin = VersionPin::from_entry(&src_entry);

    // A resume is only valid against the same source version (XFER-2).
    let mut resume = opts.resume.clone();
    if let Some(r) = &resume {
        if r.size != size || !pin_compatible(&r.pin, &pin) {
            return Err(Error::new(
                ErrorKind::Changed,
                format!("{} changed since the transfer started; restart it to avoid mixing versions", spec.src_path),
            ));
        }
        pin = r.pin.clone();
    }

    let src_caps = spec.src.capabilities();
    let dst_caps = spec.dst.capabilities();
    if !dst_caps.writable {
        return Err(Error::unsupported(format!("{} is read-only", spec.dst.display_name())));
    }

    // SAFE-6: free space.
    if resume.is_none()
        && size_known
        && let Ok(Some(free)) = spec.dst.free_space(&spec.dst_path).await
        && free < size
    {
        return Err(Error::new(
            ErrorKind::NoSpace,
            format!("not enough space at destination: need {size} bytes, {free} available"),
        ));
    }

    // §5.1 rows 1–3: same endpoint with a server-side copy (the local backend
    // implements this as reflink / kernel copy).
    if ls_vfs::same_paths(&*spec.src, &*spec.dst) && dst_caps.server_copy.is_some() && resume.is_none() {
        match spec.dst.server_copy(&spec.src_path, &spec.dst_path, &pin).await {
            Ok(entry) => {
                let verified = verify(spec, opts, &src_entry, &entry, &sink, Strategy::ServerCopy).await?;
                return Ok(TransferOutcome {
                    entry,
                    strategy: Strategy::ServerCopy,
                    why: "Source and destination are on the same system, so it copied the file itself.".into(),
                    verified,
                    bytes_transferred: 0,
                    connections_peak: 0,
                    seconds: started.elapsed().as_secs_f64(),
                });
            }
            Err(e) if e.kind == ErrorKind::Unsupported => {}
            Err(e) => return Err(e),
        }
    }

    let mut src_meta = src_entry.metadata.clone();
    src_meta.remove(ls_vfs::META_SIZE_UNKNOWN);
    let mut wo = WriteOptions {
        size: size_known.then_some(size),
        mtime_ms: if opts.preserve_mtime { src_entry.mtime_ms } else { None },
        content_type: src_entry.content_type.clone(),
        metadata: src_meta,
        overwrite: opts.overwrite,
        resume: resume.as_ref().and_then(|r| r.writer.clone()),
        direct: opts.direct,
        part_size: None,
    };
    if let ParallelWrite::Multipart(l) = &dst_caps.parallel_write {
        wo.part_size = Some(choose_part_size(if size_known { size } else { 0 }, l, opts.part_size));
    }

    let writer = first_contact(opts, || spec.dst.begin_write(&spec.dst_path, wo.clone())).await?;
    let layout = writer.layout();
    let big = size_known && size > opts.segment_threshold;

    let (strategy, why) = match layout {
        WriteLayout::Offset if big && src_caps.range_read => (
            Strategy::Segmented,
            format!(
                "Large file and the source supports ranges: split across up to {} connections.",
                opts.max_connections
            ),
        ),
        WriteLayout::Parts { part_size } if size_known && src_caps.range_read && size > part_size => (
            Strategy::MultipartParts,
            format!("Uploaded in {} parts of {} MiB in parallel.", size.div_ceil(part_size), part_size >> 20),
        ),
        _ => {
            let why = if !size_known {
                "The server did not say how big the file is; using one connection.".to_string()
            } else if !big {
                "Small file: one connection is fastest.".to_string()
            } else if !src_caps.range_read {
                "Source does not support range requests; using one connection.".to_string()
            } else {
                "Destination accepts only one sequential stream; using one connection.".to_string()
            };
            (Strategy::SingleStream, why)
        }
    };

    // Reconcile what the journal says with what the writer actually holds.
    let resumed = resume.take();
    // The journal's ranges describe one particular partial file. If the
    // writer could not reopen it (it was removed, or already renamed into
    // place before a crash) it started an empty one, and none of them hold.
    let same_partial = resumed.as_ref().is_some_and(|r| r.writer.is_some() && r.writer == writer.resume_state());
    let mut completed = resumed.map(|r| r.completed).unwrap_or_default();
    let held = writer.completed();
    if !held.is_empty() {
        completed = match layout {
            WriteLayout::Offset if same_partial => completed,
            WriteLayout::Offset => Vec::new(),
            _ => normalize(held),
        };
    } else if !matches!(layout, WriteLayout::Offset) || !same_partial {
        completed.clear();
    }
    // Record the writer before the first byte. From here on the journal knows
    // that this transfer has started on its destination, and which temp file
    // or upload belongs to it, even if the process stops before the first
    // periodic checkpoint (XFER-13). It claims no data that is not durable.
    sink.checkpoint(&ResumeState {
        pin: pin.clone(),
        size,
        completed: completed.clone(),
        writer: writer.resume_state(),
    });

    let ctx = Arc::new(Ctx {
        src: spec.src.clone(),
        src_path: spec.src_path.clone(),
        pin: pin.clone(),
        size,
        size_known,
        writer: tokio::sync::RwLock::new(Some(writer)),
        opts: opts.clone(),
        sink: sink.clone(),
        strategy,
        why: why.clone(),
        ui_bytes: AtomicI64::new(0),
        xferred: AtomicU64::new(0),
        rates: Mutex::new(HashMap::new()),
        failures: AtomicU32::new(0),
        throttled: AtomicBool::new(false),
        target: AtomicUsize::new(1),
        live: AtomicUsize::new(0),
        peak: AtomicUsize::new(0),
        retire: AtomicUsize::new(0),
    });

    let run = match (strategy, layout) {
        (Strategy::Segmented, _) => run_parallel(&ctx, completed, None).await,
        (Strategy::MultipartParts, WriteLayout::Parts { part_size }) => {
            run_parallel(&ctx, completed, Some(part_size)).await
        }
        (_, WriteLayout::Sequential { start }) => run_single(&ctx, start, layout).await,
        (_, _) => run_single(&ctx, 0, layout).await,
    };

    let writer = ctx.writer.write().await.take().expect("writer present");
    if let Err(e) = run {
        let keep = opts.keep_partial_on_cancel
            && !opts.discard.load(Ordering::Relaxed)
            && (e.is_retryable() || e.kind == ErrorKind::Cancelled || e.kind == ErrorKind::LinkExpired);
        let _ = writer.abort(keep).await;
        return Err(e);
    }

    let written = ctx.ui_bytes.load(Ordering::Relaxed).max(0) as u64;
    let size = if size_known { size } else { written };
    let mut src_entry = src_entry;
    if !size_known {
        src_entry.size = written;
    }
    sink.progress(&Progress {
        bytes_done: size,
        size,
        rate_bps: 0.0,
        connections: 0,
        strategy,
        why: why.clone(),
        segments: vec![],
        phase: Phase::Finishing,
    });
    let partial = writer.resume_state();
    let entry = match writer.finish().await {
        Ok(e) => e,
        Err(e) => {
            // The writer is gone with the call. When the error ends this attempt
            // for good (a full disk, say), nothing will come back for the temp
            // file or upload it may have left: remove it now.
            let keep = opts.keep_partial_on_cancel
                && !opts.discard.load(Ordering::Relaxed)
                && (e.is_retryable() || e.kind == ErrorKind::Cancelled || e.kind == ErrorKind::LinkExpired);
            if !keep
                && !opts.direct
                && let Some(token) = partial
            {
                let again = WriteOptions { resume: Some(token), overwrite: true, ..wo };
                if let Ok(w) = spec.dst.begin_write(&spec.dst_path, again).await {
                    let _ = w.abort(false).await;
                }
            }
            return Err(e);
        }
    };
    if entry.size != size {
        return Err(Error::other(format!(
            "size mismatch after transfer of {}: expected {size} bytes, destination has {}",
            spec.dst_path, entry.size
        )));
    }
    let verified = verify(spec, opts, &src_entry, &entry, &sink, strategy).await?;

    Ok(TransferOutcome {
        entry,
        strategy,
        why,
        verified,
        bytes_transferred: ctx.xferred.load(Ordering::Relaxed),
        connections_peak: ctx.peak.load(Ordering::Relaxed),
        seconds: started.elapsed().as_secs_f64(),
    })
}

fn pin_compatible(saved: &VersionPin, now: &VersionPin) -> bool {
    if let (Some(a), Some(b)) = (&saved.version_id, &now.version_id) {
        return a == b;
    }
    if let (Some(a), Some(b)) = (&saved.etag, &now.etag) {
        return a == b;
    }
    saved.size == now.size && (saved.mtime_ms.is_none() || now.mtime_ms.is_none() || saved.mtime_ms == now.mtime_ms)
}

/// SAFE-3..5. Size was already checked by the caller.
async fn verify(
    spec: &TransferSpec,
    opts: &TransferOptions,
    src_entry: &Entry,
    dst_entry: &Entry,
    sink: &Arc<dyn ProgressSink>,
    strategy: Strategy,
) -> Result<VerifyLevel> {
    if dst_entry.size != src_entry.size {
        return Err(Error::other(format!(
            "size mismatch: source {} bytes, destination {} bytes",
            src_entry.size, dst_entry.size
        )));
    }
    let mismatch = |how: &str| {
        Error::other(format!(
            "verification failed for {}: {how} of source and destination differ. The destination copy is not trustworthy.",
            spec.dst_path
        ))
    };
    match opts.verify {
        VerifyMode::Fast => Ok(VerifyLevel::SizeOnly),
        VerifyMode::Auto => {
            // Use a checksum both sides can provide without us reading the remote side back.
            let s = &spec.src.capabilities().checksums;
            let d = &spec.dst.capabilities().checksums;
            for kind in [
                ChecksumKind::Blake3,
                ChecksumKind::Sha256,
                ChecksumKind::Crc32c,
                ChecksumKind::Sha1,
                ChecksumKind::Md5,
            ] {
                if s.contains(&kind) && d.contains(&kind) {
                    let a = first_contact(opts, || server_checksum(spec.src.as_ref(), &spec.src_path, src_entry, kind))
                        .await?;
                    let b = first_contact(opts, || server_checksum(spec.dst.as_ref(), &spec.dst_path, dst_entry, kind))
                        .await?;
                    if let (Some(a), Some(b)) = (a, b) {
                        return if a == b { Ok(VerifyLevel::Checksum) } else { Err(mismatch("checksums")) };
                    }
                }
            }
            Ok(VerifyLevel::SizeOnly)
        }
        VerifyMode::ReadBack => {
            let size = src_entry.size;
            let done = Arc::new(AtomicU64::new(0));
            let report = |d: &Arc<AtomicU64>, sink: &Arc<dyn ProgressSink>| {
                let d = d.clone();
                let sink = sink.clone();
                let mut last = Instant::now();
                move |n: u64| {
                    let v = d.fetch_add(n, Ordering::Relaxed) + n;
                    if last.elapsed() > Duration::from_millis(100) {
                        last = Instant::now();
                        sink.progress(&Progress {
                            // A repeated read counts again.
                            bytes_done: (v / 2).min(size),
                            size,
                            rate_bps: 0.0,
                            connections: 2,
                            strategy,
                            why: String::new(),
                            segments: vec![],
                            phase: Phase::Verifying,
                        });
                    }
                }
            };
            // A read that breaks off starts over: the copy itself is in place and must not be
            // called bad because the server was busy.
            let (a, b) = tokio::join!(
                first_contact(opts, || {
                    hash_object(spec.src.as_ref(), &spec.src_path, src_entry, ChecksumKind::Blake3, report(&done, sink))
                }),
                first_contact(opts, || {
                    hash_object(spec.dst.as_ref(), &spec.dst_path, dst_entry, ChecksumKind::Blake3, report(&done, sink))
                }),
            );
            if a? == b? { Ok(VerifyLevel::ReadBack) } else { Err(mismatch("contents")) }
        }
    }
}

struct Ctx {
    src: DynBackend,
    src_path: VPath,
    pin: VersionPin,
    size: u64,
    size_known: bool,
    writer: tokio::sync::RwLock<Option<Box<dyn PartWriter>>>,
    opts: TransferOptions,
    sink: Arc<dyn ProgressSink>,
    strategy: Strategy,
    why: String,
    /// Bytes shown to the user (may run ahead of durable progress for parts).
    ui_bytes: AtomicI64,
    /// Total bytes pulled from the source, including retried ones.
    xferred: AtomicU64,
    rates: Mutex<HashMap<SegId, SegRate>>,
    failures: AtomicU32,
    throttled: AtomicBool,
    target: AtomicUsize,
    live: AtomicUsize,
    peak: AtomicUsize,
    /// Segment workers the controller wants to stop where they are.
    retire: AtomicUsize,
}

#[derive(Clone)]
struct SegRate {
    window_bytes: u64,
    rate: f64,
    slow_since: Option<Instant>,
    restarts: u32,
    kick: Arc<AtomicBool>,
}

impl Ctx {
    async fn write_at(&self, off: u64, data: Bytes) -> Result<()> {
        let g = self.writer.read().await;
        g.as_ref().expect("writer present").write_at(off, data).await
    }
    fn count(&self, id: SegId, n: u64) {
        self.xferred.fetch_add(n, Ordering::Relaxed);
        self.ui_bytes.fetch_add(n as i64, Ordering::Relaxed);
        if let Some(r) = self.rates.lock().unwrap().get_mut(&id) {
            r.window_bytes += n;
        }
    }
    fn rate_of(&self, id: SegId) -> f64 {
        self.rates.lock().unwrap().get(&id).map(|r| r.rate).unwrap_or(0.0)
    }
    /// Sleep before a retry (XFER-24): exponential back-off with jitter.
    async fn backoff(&self, e: &Error) -> Result<()> {
        let n = self.failures.fetch_add(1, Ordering::Relaxed) + 1;
        if n > self.opts.max_retries {
            return Err(Error::new(e.kind, format!("gave up after {} attempts: {}", self.opts.max_retries, e.message)));
        }
        if e.kind == ErrorKind::Throttled {
            self.throttled.store(true, Ordering::Relaxed);
        }
        let base = self.opts.retry_base_delay.as_secs_f64() * 2f64.powi(n.saturating_sub(1) as i32);
        let jitter = 0.5 + rand::random::<f64>();
        let mut wait = (base * jitter).min(30.0);
        if let Some(ra) = e.retry_after {
            wait = wait.max(ra.min(120) as f64);
        }
        tracing::debug!(attempt = n, wait, error = %e, "retrying after transient error");
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs_f64(wait)) => Ok(()),
            _ = self.opts.cancel.cancelled() => Err(Error::cancelled()),
        }
    }
}

/// Run the first call to a storage, which can fail transiently like any later one (XFER-24).
async fn first_contact<T, F: Future<Output = Result<T>>>(opts: &TransferOptions, call: impl Fn() -> F) -> Result<T> {
    let mut attempt = 0u32;
    loop {
        match call().await {
            Err(e) if e.is_retryable() && attempt < opts.max_retries => {
                attempt += 1;
                let wait = (opts.retry_base_delay.as_secs_f64()
                    * 2f64.powi(attempt as i32 - 1)
                    * (0.5 + rand::random::<f64>()))
                .min(30.0)
                .max(e.retry_after.unwrap_or(0).min(120) as f64);
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs_f64(wait)) => {}
                    _ = opts.cancel.cancelled() => return Err(Error::cancelled()),
                }
            }
            other => return other,
        }
    }
}

/// Read the next chunk with stall detection.
async fn next_chunk(s: &mut ls_vfs::ByteStream, stall: Duration) -> Option<Result<Bytes>> {
    match tokio::time::timeout(stall, s.next()).await {
        Ok(x) => x,
        Err(_) => Some(Err(Error::transient(format!("no data for {} s", stall.as_secs())))),
    }
}

async fn run_single(ctx: &Arc<Ctx>, start: u64, layout: WriteLayout) -> Result<()> {
    ctx.live.store(1, Ordering::Relaxed);
    ctx.peak.store(1, Ordering::Relaxed);
    ctx.ui_bytes.store(start as i64, Ordering::Relaxed);
    let part = match layout {
        WriteLayout::Parts { part_size } => Some(part_size as usize),
        _ => None,
    };
    let can_resume_mid =
        ctx.size_known && ctx.src.capabilities().range_read && !matches!(layout, WriteLayout::Sequential { .. });
    let mut pos = start;
    let mut last_report = Instant::now();
    let mut last_ckpt = Instant::now();
    let mut meter = Meter::new();
    if ctx.size_known && ctx.size == 0 {
        // Still create the (empty) object.
        if part.is_some() {
            ctx.write_at(0, Bytes::new()).await?;
        }
        return Ok(());
    }
    'attempt: loop {
        let mut stream = match ctx.src.read_range(&ctx.src_path, pos..ctx.size, &ctx.pin).await {
            Ok(s) => s,
            Err(e) if e.is_retryable() => {
                ctx.backoff(&e).await?;
                continue;
            }
            Err(e) => return Err(e),
        };
        let mut buf = BytesMut::new();
        let mut buf_start = pos;
        loop {
            let chunk = tokio::select! {
                c = next_chunk(&mut stream, ctx.opts.stall_timeout) => c,
                _ = ctx.opts.cancel.cancelled() => return Err(Error::cancelled()),
            };
            let chunk = match chunk {
                None => break,
                Some(Ok(c)) => c,
                Some(Err(e)) if e.is_retryable() && (can_resume_mid || pos == start) => {
                    ctx.backoff(&e).await?;
                    // Parts already uploaded stay; restart from the last part boundary.
                    ctx.ui_bytes.store(buf_start as i64, Ordering::Relaxed);
                    pos = buf_start;
                    continue 'attempt;
                }
                Some(Err(e)) => return Err(e),
            };
            if chunk.is_empty() {
                continue;
            }
            ctx.opts.limiter.acquire(chunk.len() as u64).await;
            let n = chunk.len() as u64;
            if pos + n > ctx.size {
                return Err(Error::other("source sent more data than its reported size"));
            }
            ctx.xferred.fetch_add(n, Ordering::Relaxed);
            ctx.ui_bytes.fetch_add(n as i64, Ordering::Relaxed);
            meter.add(n);
            match part {
                None => {
                    ctx.write_at(pos, chunk).await?;
                    pos += n;
                    buf_start = pos;
                }
                Some(ps) => {
                    buf.extend_from_slice(&chunk);
                    pos += n;
                    while buf.len() >= ps {
                        let b = buf.split_to(ps).freeze();
                        ctx.write_at(buf_start, b).await?;
                        buf_start += ps as u64;
                    }
                }
            }
            ctx.failures.store(0, Ordering::Relaxed);
            if last_report.elapsed() >= Duration::from_millis(100) {
                last_report = Instant::now();
                let shown_size = if ctx.size_known { ctx.size } else { 0 };
                ctx.sink.progress(&Progress {
                    bytes_done: pos,
                    size: shown_size,
                    rate_bps: meter.rate(),
                    connections: 1,
                    strategy: ctx.strategy,
                    why: ctx.why.clone(),
                    segments: vec![SegmentView {
                        range: pos..shown_size.max(pos),
                        active: true,
                        rate_bps: meter.rate(),
                    }],
                    phase: Phase::Transferring,
                });
            }
            if last_ckpt.elapsed() >= Duration::from_secs(2) && part.is_none() && ctx.size_known {
                last_ckpt = Instant::now();
                #[allow(clippy::single_range_in_vec_init)]
                checkpoint(ctx, vec![0..pos]).await;
            }
        }
        if !buf.is_empty() {
            ctx.write_at(buf_start, buf.freeze()).await?;
        }
        if ctx.size_known && pos != ctx.size {
            let e = Error::transient(format!("source ended early at {pos} of {} bytes", ctx.size));
            if can_resume_mid {
                ctx.backoff(&e).await?;
                continue;
            }
            return Err(e);
        }
        return Ok(());
    }
}

async fn checkpoint(ctx: &Arc<Ctx>, completed: Vec<Range<u64>>) {
    let g = ctx.writer.read().await;
    let Some(w) = g.as_ref() else { return };
    // Order matters (SAFE-2): `completed` was captured before the sync, and
    // every byte in it had been handed to the writer already.
    if w.sync().await.is_ok() {
        ctx.sink.checkpoint(&ResumeState { pin: ctx.pin.clone(), size: ctx.size, completed, writer: w.resume_state() });
    }
}

struct Meter {
    at: Instant,
    bytes: u64,
    rate: f64,
}
impl Meter {
    fn new() -> Self {
        Self { at: Instant::now(), bytes: 0, rate: 0.0 }
    }
    fn add(&mut self, n: u64) {
        self.bytes += n;
        let el = self.at.elapsed().as_secs_f64();
        if el >= 0.5 {
            let inst = self.bytes as f64 / el;
            self.rate = if self.rate == 0.0 { inst } else { self.rate * 0.6 + inst * 0.4 };
            self.bytes = 0;
            self.at = Instant::now();
        }
    }
    fn rate(&self) -> f64 {
        self.rate
    }
}

type Shared = Arc<Mutex<Planner>>;

/// Segmented (`fixed_part == None`) or multipart (`Some`) transfer.
async fn run_parallel(ctx: &Arc<Ctx>, completed: Vec<Range<u64>>, fixed_part: Option<u64>) -> Result<()> {
    let max = ctx.opts.max_connections.max(1);
    let initial = ctx.opts.initial_connections.clamp(1, max);
    let cfg = PlannerConfig {
        min_split: ctx.opts.min_split,
        min_split_secs: 2.0,
        fixed_part,
        initial_segments: initial as u32,
    };
    let planner = Planner::new(ctx.size, completed, cfg);
    ctx.ui_bytes.store(planner.bytes_done() as i64, Ordering::Relaxed);
    let planner: Shared = Arc::new(Mutex::new(planner));
    ctx.target.store(initial, Ordering::Relaxed);

    let mut workers: JoinSet<Result<()>> = JoinSet::new();
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut ctl = Controller::new(initial, max);
    let mut last_second = Instant::now();
    let mut last_total = 0u64;
    let mut ewma = 0.0f64;

    loop {
        // Top up workers to the controller's target.
        while workers.len() < ctx.target.load(Ordering::Relaxed) {
            let claim = {
                let c = ctx.clone();
                planner.lock().unwrap().claim(&|id| c.rate_of(id))
            };
            let Some((id, range)) = claim else { break };
            let (c, p) = (ctx.clone(), planner.clone());
            ctx.live.fetch_add(1, Ordering::Relaxed);
            workers.spawn(async move {
                let r = worker(&c, &p, id, range, fixed_part).await;
                c.live.fetch_sub(1, Ordering::Relaxed);
                r
            });
            ctx.peak.fetch_max(workers.len(), Ordering::Relaxed);
        }
        if workers.is_empty() {
            if planner.lock().unwrap().is_complete() {
                return Ok(());
            }
            // Nothing claimable yet nothing running should be impossible.
            return Err(Error::other("transfer stalled: no work could be scheduled"));
        }

        tokio::select! {
                   _ = ctx.opts.cancel.cancelled() => {
                       workers.shutdown().await;
                       let snap = planner.lock().unwrap().snapshot();
                       checkpoint(ctx, snap).await;
                       return Err(Error::cancelled());
                   }
                   res = workers.join_next() => {
                       match res {
                           Some(Ok(Ok(()))) => {}
                           Some(Ok(Err(e))) => {
                               workers.shutdown().await;
                               let snap = planner.lock().unwrap().snapshot();
                               checkpoint(ctx, snap).await;
                               return Err(e);
                           }
                           Some(Err(join)) => {
                               workers.shutdown().await;
                               return Err(Error::other(format!("transfer worker crashed: {join}")));
                           }
                           None => {}
                       }
                   }
                   _ = tick.tick() => {
                       let el = last_second.elapsed();
                       if el >= Duration::from_secs(1) {
                           let total = ctx.xferred.load(Ordering::Relaxed);
                           let inst = (total - last_total) as f64 / el.as_secs_f64();
                           ewma = if ewma == 0.0 { inst } else { ewma * 0.6 + inst * 0.4 };
                           last_total = total;
                           last_second = Instant::now();
                           update_segment_rates(ctx, el.as_secs_f64());
                           // XFER-5: adapt the number of connections.
                           let throttled = ctx.throttled.swap(false, Ordering::Relaxed);
                           let v = ctl.step(inst, throttled, workers.len());
                           ctx.target.store(v.target, Ordering::Relaxed);
                           // A part in flight is finished rather than thrown away; its worker leaves after it.
                           ctx.retire.store(if fixed_part.is_some() { 0 } else { v.retire }, Ordering::Relaxed);
                           // SAFE-2: snapshot first, then sync, then persist.
                           let snap = planner.lock().unwrap().snapshot();
                           checkpoint(ctx, snap).await;
                       }
                       let (segments, done) = {
                           let p = planner.lock().unwrap();
                           let segs = p.remaining().into_iter().map(|(id, range, active)| SegmentView { range, active, rate_bps: ctx.rate_of(id) }).collect();
                           (segs, p.bytes_done())
                       };
                       let shown = if fixed_part.is_some() { (ctx.ui_bytes.load(Ordering::Relaxed).max(0) as u64).min(ctx.size) } else { done };
                       ctx.sink.progress(&Progress {
                           bytes_done: shown,
                           size: ctx.size,
                           rate_bps: ewma,
                           connections: workers.len(),
                           strategy: ctx.strategy,
        why: ctx.why.clone(),
                           segments,
                           phase: Phase::Transferring,
                       });
                   }
               }
    }
}

/// XFER-6: flag segments running below 20 % of the median for 5 s.
fn update_segment_rates(ctx: &Arc<Ctx>, secs: f64) {
    let mut rates = ctx.rates.lock().unwrap();
    for r in rates.values_mut() {
        let inst = r.window_bytes as f64 / secs;
        r.rate = if r.rate == 0.0 { inst } else { r.rate * 0.5 + inst * 0.5 };
        r.window_bytes = 0;
    }
    let mut v: Vec<f64> = rates.values().map(|r| r.rate).collect();
    if v.len() < 3 {
        return;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let median = v[v.len() / 2];
    for r in rates.values_mut() {
        if median > 0.0 && r.rate < median * 0.2 {
            let since = *r.slow_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= Duration::from_secs(5) && r.restarts < 3 {
                r.restarts += 1;
                r.slow_since = None;
                r.kick.store(true, Ordering::Relaxed);
            }
        } else {
            r.slow_since = None;
        }
    }
}

/// Hill-climbing connection controller (XFER-5).
///
/// Once the rate has settled it adds connections (a probe) and looks at the
/// rate again. A probe that pays off is kept and followed by the next one; a
/// probe that does not is taken back, and the controller rests before it
/// tries again, longer each time. When every probe pays off in proportion to
/// the connections it added (a server that limits each connection), the
/// probes grow from one connection to two and to four at a time.
struct Controller {
    target: usize,
    max: usize,
    /// Throughput and connections in use before the running probe.
    before: f64,
    base_live: usize,
    /// Seconds to let a change settle before judging it.
    settle: u32,
    hold: u32,
    probing: bool,
    /// Connections the next probe adds.
    grow: usize,
    /// Probes in a row that did not pay off.
    misses: u32,
    samples: Vec<f64>,
}

/// What the controller wants after a step.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Verdict {
    target: usize,
    /// Connections to stop now, in the middle of their segments.
    retire: usize,
}

/// The largest probe, in connections.
const MAX_GROW: usize = 4;

impl Controller {
    fn new(initial: usize, max: usize) -> Self {
        Self {
            target: initial,
            max,
            before: 0.0,
            base_live: initial,
            settle: 2,
            hold: 0,
            probing: false,
            grow: 1,
            misses: 0,
            samples: vec![],
        }
    }

    /// One call per second: the rate of that second, whether the source
    /// asked us to slow down, and the connections in use.
    fn step(&mut self, rate: f64, throttled: bool, live: usize) -> Verdict {
        let keep = |target| Verdict { target, retire: 0 };
        if throttled {
            self.target = (self.target.saturating_sub(1).max(1)).min(live.max(1));
            self.max = self.max.min(self.target.max(1) + 1);
            self.hold = 30;
            self.probing = false;
            self.grow = 1;
            self.samples.clear();
            return keep(self.target);
        }
        if self.hold > 0 {
            self.hold -= 1;
            return keep(self.target);
        }
        self.samples.push(rate);
        if (self.samples.len() as u32) < self.settle {
            return keep(self.target);
        }
        let avg = self.samples.iter().sum::<f64>() / self.samples.len() as f64;
        let last = *self.samples.last().unwrap_or(&avg);
        self.samples.clear();
        if !self.probing {
            if live < self.max {
                self.probe_from(avg, live);
            } else {
                self.target = self.target.min(self.max);
            }
            return keep(self.target);
        }
        self.probing = false;
        let added = live.saturating_sub(self.base_live);
        if added == 0 {
            // The probe added nothing (no work left to split off): that says
            // nothing about the source. Ask again shortly.
            self.target = live.max(1);
            self.hold = 3;
            return keep(self.target);
        }
        let share = added as f64 / self.base_live.max(1) as f64;
        // One more connection among many can bring only a little: ask for
        // 5 %, or for less where even a full share would be under 12 %.
        if avg >= self.before * (1.0 + (0.4 * share).min(0.05)) {
            self.misses = 0;
            // Did each new connection bring about as much as each old one?
            let in_proportion = avg.max(last) >= self.before * (1.0 + 0.7 * share);
            self.grow = if in_proportion { (self.grow * 2).min(MAX_GROW) } else { 1 };
            if !in_proportion && added > 1 {
                // Several were added and only some of them paid: keep as many
                // as the gain accounts for and take the others back.
                let gain = avg / self.before.max(f64::MIN_POSITIVE) - 1.0;
                let useful = ((gain * self.base_live as f64 - 0.01).ceil().max(1.0) as usize).min(added);
                self.target = self.base_live + useful;
                self.hold = 3;
                return Verdict { target: self.target, retire: added - useful };
            }
            if live < self.max {
                self.probe_from(avg, live);
            } else {
                self.target = live;
                self.hold = 30;
            }
            keep(self.target)
        } else {
            // No gain: give the added connections up and rest, longer after every miss in a row.
            self.target = self.base_live.max(1);
            self.hold = match self.misses {
                0 => 10,
                1 => 20,
                2 => 40,
                _ => 60,
            };
            self.misses += 1;
            self.grow = 1;
            Verdict { target: self.target, retire: added }
        }
    }

    fn probe_from(&mut self, rate: f64, live: usize) {
        self.before = rate;
        self.base_live = live;
        // Counted from the connections really in use, so that a probe always adds some.
        self.target = (live + self.grow).min(self.max);
        self.probing = true;
    }
}

async fn worker(
    ctx: &Arc<Ctx>,
    planner: &Shared,
    mut id: SegId,
    mut range: Range<u64>,
    fixed: Option<u64>,
) -> Result<()> {
    loop {
        let kick = Arc::new(AtomicBool::new(false));
        {
            let mut rates = ctx.rates.lock().unwrap();
            let restarts = rates.get(&id).map(|r| r.restarts).unwrap_or(0);
            rates.insert(id, SegRate { window_bytes: 0, rate: 0.0, slow_since: None, restarts, kick: kick.clone() });
        }
        let res = if fixed.is_some() {
            run_part(ctx, planner, id, range.clone()).await
        } else {
            run_segment(ctx, planner, id, range.clone(), &kick).await
        };
        match res {
            Ok(()) => {
                ctx.rates.lock().unwrap().remove(&id);
            }
            Err(e) => {
                planner.lock().unwrap().release(id);
                ctx.rates.lock().unwrap().remove(&id);
                if e.kind == ErrorKind::Cancelled || !e.is_retryable() {
                    return Err(e);
                }
                ctx.backoff(&e).await?;
            }
        }
        // Scale down: exit if there are more workers than wanted.
        if ctx.live.load(Ordering::Relaxed) > ctx.target.load(Ordering::Relaxed) {
            return Ok(());
        }
        let next = {
            let c = ctx.clone();
            planner.lock().unwrap().claim(&|i| c.rate_of(i))
        };
        match next {
            Some((i, r)) => {
                id = i;
                range = r;
            }
            None => return Ok(()),
        }
    }
}

/// One dynamic segment: stream straight to its offset (XFER-7).
async fn run_segment(ctx: &Arc<Ctx>, planner: &Shared, id: SegId, range: Range<u64>, kick: &AtomicBool) -> Result<()> {
    let mut pos = range.start;
    'conn: loop {
        let Some(end) = planner.lock().unwrap().end_of(id) else {
            return Ok(());
        };
        if pos >= end {
            return Ok(());
        }
        let mut stream = ctx.src.read_range(&ctx.src_path, pos..end, &ctx.pin).await?;
        loop {
            let chunk = tokio::select! {
                c = next_chunk(&mut stream, ctx.opts.stall_timeout) => c,
                _ = ctx.opts.cancel.cancelled() => return Err(Error::cancelled()),
            };
            let chunk = match chunk {
                Some(c) => c?,
                None => {
                    let end = planner.lock().unwrap().end_of(id);
                    return match end {
                        None => Ok(()),
                        Some(e) if pos >= e => Ok(()),
                        Some(e) => Err(Error::transient(format!("segment ended early at {pos}, expected {e}"))),
                    };
                }
            };
            if chunk.is_empty() {
                continue;
            }
            // The tail may have been stolen since we asked: trim to the current end.
            let Some(end) = planner.lock().unwrap().end_of(id) else {
                return Ok(());
            };
            let allowed = end.saturating_sub(pos).min(chunk.len() as u64) as usize;
            if allowed == 0 {
                return Ok(());
            }
            let chunk = chunk.slice(..allowed);
            ctx.opts.limiter.acquire(allowed as u64).await;
            ctx.write_at(pos, chunk).await?;
            // Mark progress only after the write was accepted.
            let (took, finished) = planner.lock().unwrap().advance(id, allowed as u64);
            pos += took;
            ctx.count(id, took);
            ctx.failures.store(0, Ordering::Relaxed);
            if finished {
                return Ok(());
            }
            if kick.swap(false, Ordering::Relaxed) {
                tracing::debug!(segment = id, "slow segment: reconnecting");
                continue 'conn;
            }
            // The controller takes a connection back: bank what this one wrote
            // and leave the rest of the segment for whoever is free next.
            if ctx.retire.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1)).is_ok() {
                planner.lock().unwrap().release(id);
                return Ok(());
            }
        }
    }
}

/// One fixed part: buffer it whole, then hand it to the writer.
async fn run_part(ctx: &Arc<Ctx>, planner: &Shared, id: SegId, range: Range<u64>) -> Result<()> {
    let len = range.end - range.start;
    let permits = ctx.opts.memory.permits_for(len);
    let _mem = tokio::select! {
        p = ctx.opts.memory.sem.clone().acquire_many_owned(permits) => p.map_err(|_| Error::other("memory budget closed"))?,
        _ = ctx.opts.cancel.cancelled() => return Err(Error::cancelled()),
    };
    let mut buf = BytesMut::with_capacity(len as usize);
    let mut counted = 0u64;
    let r: Result<()> = async {
        if len > 0 {
            let mut stream = ctx.src.read_range(&ctx.src_path, range.clone(), &ctx.pin).await?;
            loop {
                let chunk = tokio::select! {
                    c = next_chunk(&mut stream, ctx.opts.stall_timeout) => c,
                    _ = ctx.opts.cancel.cancelled() => return Err(Error::cancelled()),
                };
                let Some(chunk) = chunk else { break };
                let chunk = chunk?;
                if buf.len() + chunk.len() > len as usize {
                    return Err(Error::other("source sent more data than requested"));
                }
                ctx.opts.limiter.acquire(chunk.len() as u64).await;
                ctx.count(id, chunk.len() as u64);
                counted += chunk.len() as u64;
                buf.extend_from_slice(&chunk);
            }
            if buf.len() as u64 != len {
                return Err(Error::transient(format!("part ended early: got {} of {len} bytes", buf.len())));
            }
        }
        ctx.write_at(range.start, buf.freeze()).await?;
        Ok(())
    }
    .await;
    match r {
        Ok(()) => {
            planner.lock().unwrap().advance(id, len);
            ctx.failures.store(0, Ordering::Relaxed);
            Ok(())
        }
        Err(e) => {
            // The part will be redone from its start: take its bytes back off the display.
            ctx.ui_bytes.fetch_sub(counted as i64, Ordering::Relaxed);
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controller_grows_while_it_pays_and_backs_off() {
        let mut c = Controller::new(4, 16);
        // Throughput proportional to connections up to 8, flat after.
        let rate = |n: usize| (n.min(8) as f64) * 10.0;
        let mut t = 4;
        for _ in 0..200 {
            t = c.step(rate(t), false, t).target;
        }
        assert!((8..=9).contains(&t), "settled at {t}");
        let t2 = c.step(rate(t), true, t).target;
        assert!(t2 < t, "throttling must reduce connections");
    }

    /// The controller alone, against a model in which connections that were
    /// added stay until they are retired (workers in long segments).
    fn climb(rate: impl Fn(usize, u32) -> f64, initial: usize, max: usize, seconds: u32) -> Vec<usize> {
        let mut c = Controller::new(initial, max);
        let mut live = initial;
        let mut line = vec![];
        for sec in 0..seconds {
            let v = c.step(rate(live, sec), false, live);
            assert!(v.target <= max && v.target >= 1);
            // Workers are added at once and leave only when retired.
            live = live.max(v.target) - v.retire.min(live.saturating_sub(1));
            line.push(live);
        }
        line
    }

    #[test]
    fn a_probe_always_adds_a_connection_even_after_a_failed_one() {
        // Proportional gain, but the first probe is judged on a bad sample.
        let line = climb(|n, sec| if (2..4).contains(&sec) { n as f64 * 5.0 } else { n as f64 * 10.0 }, 4, 16, 60);
        assert_eq!(*line.last().unwrap(), 16, "{line:?}");
        assert_eq!(line[4], 4, "the failed probe was not taken back: {line:?}");
    }

    #[test]
    fn steps_grow_only_while_every_probe_pays_in_proportion() {
        let line = climb(|n, _| n as f64 * 10.0, 4, 16, 12);
        assert_eq!(line, [4, 5, 5, 7, 7, 11, 11, 15, 15, 16, 16, 16]);
        // Half a share per connection: it pays, but not in proportion, so one at a time.
        let line = climb(|n, _| 40.0 + n as f64 * 5.0, 4, 16, 12);
        assert_eq!(line, [4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10]);
    }

    #[test]
    fn no_gain_means_no_more_connections_and_longer_rests() {
        let line = climb(|_, _| 100.0, 4, 16, 200);
        assert!(line.iter().all(|&n| n <= 5), "{line:?}");
        // Seconds at which a probe starts: after 10, 20, 40, then 60 seconds of rest.
        let starts: Vec<usize> = (1..line.len()).filter(|&i| line[i] == 5 && line[i - 1] == 4).collect();
        assert_eq!(starts, [1, 15, 39, 83, 147], "{line:?}");
    }

    #[test]
    fn a_probe_that_added_nothing_is_no_verdict() {
        let mut c = Controller::new(4, 16);
        // Nothing can be split off: the connections in use stay at 4 whatever the target.
        for _ in 0..40 {
            let v = c.step(100.0, false, 4);
            assert_eq!(v.retire, 0);
            assert!(v.target <= 5);
        }
        assert_eq!(c.misses, 0, "probes that added nothing were counted as failures");
    }
}
