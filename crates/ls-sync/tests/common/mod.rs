//! Shared test rig: an engine over two in-memory backends, plus a wrapper
//! that adds what the plain in-memory backend lacks (file ids, checksums,
//! unreadable folders).
#![allow(dead_code)]

use async_trait::async_trait;
use futures::StreamExt;
use ls_engine::{Engine, EngineSettings, Journal, Location, MapResolver};
use ls_sync::*;
use ls_testkit::{MemBackend, vp};
use ls_vfs::Result;
use ls_vfs::*;
use std::collections::HashSet;
use std::ops::Range;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub const T0: i64 = 1_700_000_000_000;

pub fn at(remote: &str, path: &str) -> Location {
    Location::new(remote, vp(path))
}

fn fake_sum(data: &[u8]) -> String {
    let h = data.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01b3));
    format!("{h:016x}{:08x}", data.len())
}

/// Decorates a [`MemBackend`].
pub struct Wrap {
    pub inner: MemBackend,
    caps: Capabilities,
    /// Entries carry a stable id (the in-memory etag survives renames).
    pub file_ids: bool,
    /// Listings carry checksums.
    pub listed_sums: bool,
    /// Folders whose listing fails.
    pub deny: Mutex<HashSet<VPath>>,
}

impl Wrap {
    pub fn new(inner: &MemBackend) -> Self {
        Self {
            inner: inner.clone(),
            caps: inner.capabilities().clone(),
            file_ids: false,
            listed_sums: false,
            deny: Mutex::new(HashSet::new()),
        }
    }
    pub fn caps(mut self, f: impl FnOnce(&mut Capabilities)) -> Self {
        f(&mut self.caps);
        self
    }
    pub fn file_ids(mut self) -> Self {
        self.file_ids = true;
        self
    }
    pub fn listed_sums(mut self) -> Self {
        self.listed_sums = true;
        self
    }
    /// `checksum()` answers, but listings stay bare.
    pub fn checksum_api(self) -> Self {
        self.caps(|c| c.checksums = vec![ChecksumKind::Sha256])
    }
    pub fn deny(&self, path: &str) {
        self.deny.lock().unwrap().insert(vp(path));
    }
    pub fn allow_all(&self) {
        self.deny.lock().unwrap().clear();
    }
    fn sum(&self, p: &VPath) -> Option<Checksum> {
        self.inner.get(p.as_str()).map(|d| Checksum { kind: ChecksumKind::Sha256, hex: fake_sum(&d) })
    }
    fn dress(&self, mut e: Entry) -> Entry {
        if e.is_file() {
            if self.file_ids {
                e.file_id = e.etag.clone();
            }
            if self.listed_sums {
                e.checksum = self.sum(&e.path);
            }
        }
        e
    }
}

#[async_trait]
impl Backend for Wrap {
    fn capabilities(&self) -> &Capabilities {
        &self.caps
    }
    fn endpoint_id(&self) -> String {
        self.inner.endpoint_id()
    }
    fn display_name(&self) -> String {
        self.inner.display_name()
    }
    async fn stat(&self, p: &VPath) -> Result<Entry> {
        Ok(self.dress(self.inner.stat(p).await?))
    }
    fn list(&self, p: &VPath, recursive: bool) -> EntryStream {
        if self.deny.lock().unwrap().contains(p) {
            let e = Error::new(ErrorKind::PermissionDenied, format!("access to {p} was denied"));
            return futures::stream::once(async move { Err(e) }).boxed();
        }
        let me = Wrap {
            inner: self.inner.clone(),
            caps: self.caps.clone(),
            file_ids: self.file_ids,
            listed_sums: self.listed_sums,
            deny: Mutex::new(HashSet::new()),
        };
        self.inner.list(p, recursive).map(move |b| b.map(|v| v.into_iter().map(|e| me.dress(e)).collect())).boxed()
    }
    async fn read_range(&self, p: &VPath, r: Range<u64>, pin: &VersionPin) -> Result<ByteStream> {
        self.inner.read_range(p, r, pin).await
    }
    async fn begin_write(&self, p: &VPath, o: WriteOptions) -> Result<Box<dyn PartWriter>> {
        self.inner.begin_write(p, o).await
    }
    async fn mkdir(&self, p: &VPath) -> Result<()> {
        self.inner.mkdir(p).await
    }
    async fn delete(&self, items: &[DeleteItem]) -> Vec<Result<()>> {
        self.inner.delete(items).await
    }
    async fn native_rename(&self, from: &VPath, to: &VPath, overwrite: bool) -> Result<()> {
        self.inner.native_rename(from, to, overwrite).await
    }
    async fn server_copy(&self, from: &VPath, to: &VPath, pin: &VersionPin) -> Result<Entry> {
        self.inner.server_copy(from, to, pin).await
    }
    async fn checksum(&self, p: &VPath, kind: ChecksumKind) -> Result<Option<Checksum>> {
        Ok(if self.caps.checksums.contains(&kind) { self.sum(p) } else { None })
    }
    async fn set_mtime(&self, p: &VPath, mtime_ms: i64) -> Result<()> {
        self.inner.set_mtime(p, mtime_ms).await
    }
}

pub struct Rig {
    pub engine: Engine,
    /// Remote `l`.
    pub l: MemBackend,
    /// Remote `r`.
    pub r: MemBackend,
    pub lb: DynBackend,
    pub rb: DynBackend,
    pub state: StateDb,
    pub dir: tempfile::TempDir,
}

pub fn settings() -> EngineSettings {
    EngineSettings {
        segment_threshold: 64 * 1024,
        min_split: 16 * 1024,
        retry_base_delay: Duration::from_millis(1),
        ..Default::default()
    }
}

impl Rig {
    pub fn new() -> Self {
        Self::of(MemBackend::posix("l"), MemBackend::posix("r"))
    }
    pub fn of(l: MemBackend, r: MemBackend) -> Self {
        let (lb, rb) = (l.arc(), r.arc());
        Self::with(l, r, lb, rb)
    }
    /// `lb` / `rb` are what the engine and the comparison talk to (possibly wrappers).
    pub fn with(l: MemBackend, r: MemBackend, lb: DynBackend, rb: DynBackend) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let resolver = MapResolver::new().with("l", lb.clone()).with("r", rb.clone());
        let journal = Journal::open(&dir.path().join("journal.sqlite")).unwrap();
        let engine = Engine::open(journal, Arc::new(resolver), settings()).unwrap();
        Self { engine, l, r, lb, rb, state: StateDb::open_in_memory().unwrap(), dir }
    }
    pub fn job(&self, mode: Mode) -> SyncJob {
        SyncJob::new("Test", at("l", "data"), at("r", "data"), mode)
    }
    pub fn run_opts(&self) -> RunOptions {
        RunOptions {
            lock: LockOptions { state_dir: Some(self.dir.path().to_path_buf()), ..Default::default() },
            ..Default::default()
        }
    }
    pub async fn compare(&self, job: &SyncJob) -> Comparison {
        self.compare_with(job, &CompareOptions::default()).await
    }
    pub async fn compare_with(&self, job: &SyncJob, opts: &CompareOptions) -> Comparison {
        compare(
            job,
            &job.pairs[0],
            self.lb.clone(),
            self.rb.clone(),
            Some(&self.state),
            opts,
            no_progress(),
            &CancellationToken::new(),
        )
        .await
        .unwrap()
    }
    pub async fn plan(&self, job: &SyncJob) -> Plan {
        plan(&self.compare(job).await, job)
    }
    pub async fn run(&self, job: &SyncJob, plan: &Plan) -> SyncReport {
        run(&self.engine, job, plan, Some(&self.state), &self.run_opts()).await.unwrap()
    }
    /// Compare, plan and run; the report must be clean.
    pub async fn sync(&self, job: &SyncJob) -> SyncReport {
        let p = self.plan(job).await;
        let rep = self.run(job, &p).await;
        assert!(rep.is_complete(), "failed: {:?} skipped: {:?} state: {:?}", rep.failed, rep.skipped, rep.job_state);
        rep
    }
    /// File paths under `data/` on a side, relative to it.
    pub fn files(&self, b: &MemBackend) -> Vec<String> {
        b.paths().into_iter().filter_map(|p| p.strip_prefix("data/").map(str::to_string)).collect()
    }
}

/// The plan row for a path.
pub fn row<'a>(p: &'a Plan, path: &str) -> &'a PlanRow {
    p.rows().iter().find(|r| r.path() == path).unwrap_or_else(|| panic!("no row for {path}: {:?}", paths(p)))
}
pub fn row_index(p: &Plan, path: &str) -> usize {
    p.rows().iter().position(|r| r.path() == path).unwrap_or_else(|| panic!("no row for {path}"))
}
pub fn paths(p: &Plan) -> Vec<(String, Operation)> {
    p.rows().iter().map(|r| (r.path().to_string(), r.op)).collect()
}
pub fn diff<'a>(c: &'a Comparison, path: &str) -> &'a Diff {
    c.diffs.iter().find(|d| d.display_path() == path).unwrap_or_else(|| panic!("no difference for {path}"))
}
