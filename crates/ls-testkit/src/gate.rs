//! A wrapper that injects crashes and faults into any backend (spec §12.2).
//!
//! `Gate` forwards every call to the backend it wraps, after showing the call
//! to a test-supplied hook. The hook can let it pass, fail it, or throw the
//! crash switch. Once the switch is thrown the client process counts as dead:
//! every further call fails with [`crate::CRASH`] and changes nothing, while
//! whatever is stored on the "server" (files, objects, unfinished uploads)
//! stays as it was. Clearing the switch is the restart.
//!
//! Unlike [`crate::Faults`] this works with real backends too, e.g. the local
//! disk backend, where temp-file names matter.

use crate::CRASH;
use async_trait::async_trait;
use bytes::Bytes;
use futures::StreamExt;
use ls_vfs::*;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// Which backend call is about to happen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum GateOp {
    Stat,
    List,
    Read,
    /// One chunk of a read stream is about to be handed over.
    ReadChunk,
    BeginWrite,
    Write,
    Sync,
    Finish,
    Abort,
    Mkdir,
    Delete,
    Rename,
    Copy,
    SetMtime,
    Other,
}

impl GateOp {
    /// Does this call change what is stored?
    pub fn mutates(self) -> bool {
        use GateOp::*;
        matches!(self, BeginWrite | Write | Finish | Abort | Mkdir | Delete | Rename | Copy | SetMtime)
    }
}

/// One call, as shown to the hook.
#[derive(Debug, Clone)]
pub struct GateCall {
    pub op: GateOp,
    pub path: Option<VPath>,
    /// 1-based count of calls through this gate (read chunks included).
    pub n: u64,
    /// 1-based count of mutating calls through this gate.
    pub n_mut: u64,
    /// Bytes handed to `write_at` so far, this call excluded.
    pub written: u64,
    /// Length of the data for `Write` and `ReadChunk`, else 0.
    pub len: u64,
    /// Offset for `Write`, range start for `Read`.
    pub offset: u64,
}

pub enum GateVerdict {
    Pass,
    /// The call fails with this error and is not carried out.
    Fail(Error),
    /// The process dies before the call is carried out.
    Crash,
    /// The call is carried out, and the process dies before it learns the result.
    CrashAfter,
}

pub type GateHook = Box<dyn Fn(&GateCall) -> GateVerdict + Send + Sync>;

struct Shared {
    inner: DynBackend,
    switch: Arc<AtomicBool>,
    hook: Mutex<Option<GateHook>>,
    n: AtomicU64,
    n_mut: AtomicU64,
    written: AtomicU64,
    free: Mutex<Option<u64>>,
    log: Mutex<Vec<(GateOp, Option<VPath>)>>,
}

#[derive(Clone)]
pub struct Gate(Arc<Shared>);

fn crash() -> Error {
    Error::other(CRASH)
}

impl Gate {
    /// Wrap `inner`. All gates of one test share `switch`.
    pub fn new(inner: DynBackend, switch: Arc<AtomicBool>) -> Self {
        Self(Arc::new(Shared {
            inner,
            switch,
            hook: Mutex::new(None),
            n: AtomicU64::new(0),
            n_mut: AtomicU64::new(0),
            written: AtomicU64::new(0),
            free: Mutex::new(None),
            log: Mutex::new(Vec::new()),
        }))
    }
    pub fn arc(&self) -> DynBackend {
        Arc::new(self.clone())
    }
    pub fn set_hook(&self, hook: GateHook) {
        *self.0.hook.lock().unwrap() = Some(hook);
    }
    pub fn clear_hook(&self) {
        *self.0.hook.lock().unwrap() = None;
    }
    /// Report this much free space instead of asking the wrapped backend.
    pub fn set_free_space(&self, bytes: Option<u64>) {
        *self.0.free.lock().unwrap() = bytes;
    }
    /// Calls seen so far (read chunks included).
    pub fn calls(&self) -> u64 {
        self.0.n.load(Ordering::SeqCst)
    }
    pub fn mutating_calls(&self) -> u64 {
        self.0.n_mut.load(Ordering::SeqCst)
    }
    /// Every mutating call that was carried out, in order.
    pub fn mutations(&self) -> Vec<(GateOp, Option<VPath>)> {
        self.0.log.lock().unwrap().clone()
    }
    pub fn is_dead(&self) -> bool {
        self.0.switch.load(Ordering::SeqCst)
    }

    /// Returns `Ok(true)` when the process must die right after the call.
    fn check(&self, op: GateOp, path: Option<&VPath>, len: u64, offset: u64) -> Result<bool> {
        let s = &self.0;
        if s.switch.load(Ordering::SeqCst) {
            return Err(crash());
        }
        let n = s.n.fetch_add(1, Ordering::SeqCst) + 1;
        let n_mut =
            if op.mutates() { s.n_mut.fetch_add(1, Ordering::SeqCst) + 1 } else { s.n_mut.load(Ordering::SeqCst) };
        // The hook and the byte count are one step: with several parts being
        // written at once, "fail once N bytes are written" must mean exactly N.
        let hook = s.hook.lock().unwrap();
        let call =
            GateCall { op, path: path.cloned(), n, n_mut, written: s.written.load(Ordering::SeqCst), len, offset };
        let verdict = match &*hook {
            Some(h) => h(&call),
            None => GateVerdict::Pass,
        };
        if op == GateOp::Write && matches!(verdict, GateVerdict::Pass | GateVerdict::CrashAfter) {
            s.written.fetch_add(len, Ordering::SeqCst);
        }
        drop(hook);
        let after = match verdict {
            GateVerdict::Pass => false,
            GateVerdict::Fail(e) => return Err(e),
            GateVerdict::Crash => {
                s.switch.store(true, Ordering::SeqCst);
                return Err(crash());
            }
            GateVerdict::CrashAfter => true,
        };
        if op.mutates() {
            s.log.lock().unwrap().push((op, path.cloned()));
        }
        Ok(after)
    }

    /// Carry out a call that passed the check; if the process is to die after
    /// it, throw the switch and lose the answer.
    fn done<T>(&self, die: bool, r: Result<T>) -> Result<T> {
        if die {
            self.0.switch.store(true, Ordering::SeqCst);
            return Err(crash());
        }
        r
    }
}

#[async_trait]
impl Backend for Gate {
    fn capabilities(&self) -> &Capabilities {
        self.0.inner.capabilities()
    }
    fn endpoint_id(&self) -> String {
        self.0.inner.endpoint_id()
    }
    fn full_path(&self, p: &VPath) -> VPath {
        self.0.inner.full_path(p)
    }
    fn start_folder(&self) -> VPath {
        self.0.inner.start_folder()
    }
    fn display_name(&self) -> String {
        self.0.inner.display_name()
    }
    async fn stat(&self, p: &VPath) -> Result<Entry> {
        let die = self.check(GateOp::Stat, Some(p), 0, 0)?;
        let r = self.0.inner.stat(p).await;
        self.done(die, r)
    }
    async fn stat_object(&self, p: &VPath) -> Result<Option<Entry>> {
        let die = self.check(GateOp::Stat, Some(p), 0, 0)?;
        let r = self.0.inner.stat_object(p).await;
        self.done(die, r)
    }
    fn list(&self, p: &VPath, recursive: bool) -> EntryStream {
        let me = self.clone();
        let p = p.clone();
        async_stream::try_stream! {
            let die = me.check(GateOp::List, Some(&p), 0, 0)?;
            let mut s = me.0.inner.list(&p, recursive);
            while let Some(batch) = s.next().await {
                if die || me.is_dead() {
                    me.done::<()>(true, Ok(()))?;
                }
                yield batch?;
            }
        }
        .boxed()
    }
    async fn read_range(&self, p: &VPath, r: Range<u64>, pin: &VersionPin) -> Result<ByteStream> {
        let die = self.check(GateOp::Read, Some(p), r.end.saturating_sub(r.start), r.start)?;
        let got = self.0.inner.read_range(p, r.clone(), pin).await;
        let mut s = self.done(die, got)?;
        let me = self.clone();
        let p = p.clone();
        let mut at = r.start;
        Ok(async_stream::stream! {
            while let Some(chunk) = s.next().await {
                let len = chunk.as_ref().map(|c| c.len() as u64).unwrap_or(0);
                match me.check(GateOp::ReadChunk, Some(&p), len, at) {
                    Ok(false) => {}
                    Ok(true) => {
                        me.0.switch.store(true, Ordering::SeqCst);
                        yield Err(crash());
                        return;
                    }
                    Err(e) => {
                        yield Err(e);
                        return;
                    }
                }
                at += len;
                yield chunk;
            }
        }
        .boxed())
    }
    async fn begin_write(&self, p: &VPath, o: WriteOptions) -> Result<Box<dyn PartWriter>> {
        let die = self.check(GateOp::BeginWrite, Some(p), 0, 0)?;
        let r = self.0.inner.begin_write(p, o).await;
        let w = self.done(die, r)?;
        Ok(Box::new(GateWriter { gate: self.clone(), path: p.clone(), inner: w }))
    }
    async fn mkdir(&self, p: &VPath) -> Result<()> {
        let die = self.check(GateOp::Mkdir, Some(p), 0, 0)?;
        let r = self.0.inner.mkdir(p).await;
        self.done(die, r)
    }
    async fn delete(&self, items: &[DeleteItem]) -> Vec<Result<()>> {
        // One item at a time, so a crash can fall inside a batch.
        let mut out = Vec::with_capacity(items.len());
        for it in items {
            let r = match self.check(GateOp::Delete, Some(&it.path), 0, 0) {
                Err(e) => Err(e),
                Ok(die) => {
                    let r = self.0.inner.delete(std::slice::from_ref(it)).await.into_iter().next().unwrap_or(Ok(()));
                    self.done(die, r)
                }
            };
            out.push(r);
        }
        out
    }
    async fn native_rename(&self, from: &VPath, to: &VPath, overwrite: bool) -> Result<()> {
        let die = self.check(GateOp::Rename, Some(from), 0, 0)?;
        let r = self.0.inner.native_rename(from, to, overwrite).await;
        self.done(die, r)
    }
    async fn server_copy(&self, from: &VPath, to: &VPath, pin: &VersionPin) -> Result<Entry> {
        let die = self.check(GateOp::Copy, Some(from), 0, 0)?;
        let r = self.0.inner.server_copy(from, to, pin).await;
        self.done(die, r)
    }
    async fn checksum(&self, p: &VPath, kind: ChecksumKind) -> Result<Option<Checksum>> {
        let die = self.check(GateOp::Other, Some(p), 0, 0)?;
        let r = self.0.inner.checksum(p, kind).await;
        self.done(die, r)
    }
    async fn set_mtime(&self, p: &VPath, mtime_ms: i64) -> Result<()> {
        let die = self.check(GateOp::SetMtime, Some(p), 0, 0)?;
        let r = self.0.inner.set_mtime(p, mtime_ms).await;
        self.done(die, r)
    }
    async fn free_space(&self, p: &VPath) -> Result<Option<u64>> {
        self.check(GateOp::Other, Some(p), 0, 0)?;
        if let Some(f) = *self.0.free.lock().unwrap() {
            return Ok(Some(f));
        }
        self.0.inner.free_space(p).await
    }
    async fn share_link(&self, p: &VPath, expires_secs: u64) -> Result<ShareLink> {
        self.check(GateOp::Other, Some(p), 0, 0)?;
        self.0.inner.share_link(p, expires_secs).await
    }
    async fn delete_blocked(&self, p: &VPath) -> Result<bool> {
        self.check(GateOp::Other, Some(p), 0, 0)?;
        self.0.inner.delete_blocked(p).await
    }
    async fn list_abandoned_uploads(&self) -> Result<Vec<AbandonedUpload>> {
        self.check(GateOp::Other, None, 0, 0)?;
        self.0.inner.list_abandoned_uploads().await
    }
    async fn abort_abandoned_upload(&self, u: &AbandonedUpload) -> Result<()> {
        let die = self.check(GateOp::Abort, Some(&u.path), 0, 0)?;
        let r = self.0.inner.abort_abandoned_upload(u).await;
        self.done(die, r)
    }
    async fn close(&self) {
        self.0.inner.close().await
    }
}

struct GateWriter {
    gate: Gate,
    path: VPath,
    inner: Box<dyn PartWriter>,
}

#[async_trait]
impl PartWriter for GateWriter {
    fn layout(&self) -> WriteLayout {
        self.inner.layout()
    }
    async fn write_at(&self, offset: u64, data: Bytes) -> Result<()> {
        let die = self.gate.check(GateOp::Write, Some(&self.path), data.len() as u64, offset)?;
        let r = self.inner.write_at(offset, data).await;
        self.gate.done(die, r)
    }
    async fn sync(&self) -> Result<()> {
        let die = self.gate.check(GateOp::Sync, Some(&self.path), 0, 0)?;
        let r = self.inner.sync().await;
        self.gate.done(die, r)
    }
    fn resume_state(&self) -> Option<serde_json::Value> {
        self.inner.resume_state()
    }
    fn completed(&self) -> Vec<Range<u64>> {
        self.inner.completed()
    }
    async fn finish(self: Box<Self>) -> Result<Entry> {
        let me = *self;
        let die = match me.gate.check(GateOp::Finish, Some(&me.path), 0, 0) {
            Ok(d) => d,
            Err(e) => {
                // A dead process finishes nothing, but it does let go of its
                // file handles: keep what was written, like a kill would.
                let _ = me.inner.abort(true).await;
                return Err(e);
            }
        };
        let r = me.inner.finish().await;
        me.gate.done(die, r)
    }
    async fn abort(self: Box<Self>, keep_partial: bool) -> Result<()> {
        let me = *self;
        match me.gate.check(GateOp::Abort, Some(&me.path), 0, 0) {
            Ok(die) => {
                let r = me.inner.abort(keep_partial).await;
                me.gate.done(die, r)
            }
            Err(e) => {
                // Dead or failed: nothing is cleaned up, the partial data stays.
                let _ = me.inner.abort(true).await;
                Err(e)
            }
        }
    }
}
