//! Scanning both sides of a folder pair and classifying every path
//! (SYNC-2, SYNC-3, SYNC-5, SYNC-9, VFS-6).
//!
//! Both listings are collected into compact records, sorted by a matching key
//! and merged together with the state database in one pass, so the cost is
//! `O(n log n)` and only the differences are kept afterwards.

use crate::error::{Result, SyncError};
use crate::filter::{DirVerdict, FilterSet};
use crate::lock::LOCK_FILE_NAME;
use crate::model::{CompareBy, DeletionPolicy, FolderPair, Side, SyncJob};
use crate::state::{NoState, STATE_FILE_NAME, SideState, StateCursor, StateDb, StateRow};
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use ls_vfs::{Checksum, ChecksumKind, DynBackend, Entry, EntryKind, ErrorKind, NameRules, VPath, VersionPin};
use serde::Serialize;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use tokio_util::sync::CancellationToken;

const HOUR_MS: i64 = 3_600_000;

/// How one path differs between the two sides.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Category {
    /// Never stored in [`Comparison::diffs`]; counted in [`Comparison::equal_files`].
    Equal,
    LeftOnly,
    RightOnly,
    LeftNewer,
    RightNewer,
    /// Same time but different size, or different content.
    Different,
    /// Cannot be decided from the two listings alone.
    Conflict,
}

impl Category {
    pub fn label(self) -> &'static str {
        match self {
            Category::Equal => "Equal",
            Category::LeftOnly => "Only on the left",
            Category::RightOnly => "Only on the right",
            Category::LeftNewer => "Newer on the left",
            Category::RightNewer => "Newer on the right",
            Category::Different => "Different",
            Category::Conflict => "Conflict",
        }
    }
}

/// What the state database knows about a differing item (SYNC-4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Baseline {
    /// The item was never recorded as synchronized.
    None,
    /// It was synchronized before; these say which side changed since
    /// (a side that no longer has the item counts as changed).
    Known { left_changed: bool, right_changed: bool },
}

/// Why an item must not be touched automatically.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Blocked {
    /// SYNC-9: it lies in a folder that could not be read.
    UnreadableFolder,
    /// A file on one side and a folder on the other.
    FileVersusFolder,
    /// Inside a folder that is a file on the other side.
    InsideFileVersusFolder,
    /// Two names differ only by letter case (or by substituted characters)
    /// and the other side cannot hold both.
    NameCollision,
    /// VFS-6: the name is not allowed on the other side and substitution is off.
    IllegalName,
}

impl Blocked {
    pub fn message(self) -> &'static str {
        match self {
            Blocked::UnreadableFolder => {
                "Left alone: it is inside a folder that could not be read, so its real state is unknown."
            }
            Blocked::FileVersusFolder => {
                "A file on one side and a folder on the other have the same name. Rename one of them."
            }
            Blocked::InsideFileVersusFolder => {
                "Left alone: its folder is a file on the other side. Rename one of them first."
            }
            Blocked::NameCollision => {
                "Two names differ only by upper and lower case, and the other side cannot keep both. Rename one of them."
            }
            Blocked::IllegalName => {
                "The name contains characters the other side does not allow. Rename it, or turn on character substitution."
            }
        }
    }
}

/// One side of an item as found by the scan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Meta {
    /// Path relative to the pair's root, as spelled on this side.
    pub rel: Box<str>,
    pub is_dir: bool,
    pub size: u64,
    pub mtime_ms: Option<i64>,
    pub file_id: Option<Box<str>>,
    pub checksum: Option<Box<Checksum>>,
}

impl Meta {
    fn from_entry(rel: Box<str>, e: Entry) -> Self {
        Meta {
            rel,
            is_dir: e.kind == EntryKind::Dir,
            size: e.size,
            mtime_ms: e.mtime_ms,
            file_id: e.file_id.map(Into::into),
            checksum: e.checksum.map(Box::new),
        }
    }
    pub(crate) fn state(&self) -> SideState {
        SideState {
            size: self.size,
            mtime_ms: self.mtime_ms,
            file_id: self.file_id.as_deref().map(str::to_string),
            checksum: self.checksum.as_ref().map(|c| format!("{:?}:{}", c.kind, c.hex)),
        }
    }
}

/// One path that is not the same on both sides.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Diff {
    /// Matching key: the relative path, lower-cased when a side ignores case.
    pub key: Box<str>,
    pub is_dir: bool,
    pub category: Category,
    pub left: Option<Meta>,
    pub right: Option<Meta>,
    pub baseline: Baseline,
    pub blocked: Option<Blocked>,
    /// Content comparison was wanted but would need a download that was not allowed.
    pub unverified: bool,
    /// A folder that holds items the filters left out (or links); never deleted.
    pub keep_left: bool,
    pub keep_right: bool,
    /// The relative path the item gets if it is created on that side, when it
    /// differs from the other side's spelling (case of existing folders, VFS-6).
    pub left_target: Option<Box<str>>,
    pub right_target: Option<Box<str>>,
    /// VFS-6: characters were substituted in the target name.
    pub renamed_for_target: bool,
}

impl Diff {
    /// The relative path on `side`: where the item is, or where it would be created.
    pub fn rel(&self, side: Side) -> &str {
        let (own, target, other) = match side {
            Side::Left => (&self.left, &self.left_target, &self.right),
            Side::Right => (&self.right, &self.right_target, &self.left),
        };
        if let Some(m) = own {
            return &m.rel;
        }
        if let Some(t) = target {
            return t;
        }
        other.as_ref().map(|m| &*m.rel).unwrap_or(&self.key)
    }
    /// The path to show: the left spelling when there is one.
    pub fn display_path(&self) -> &str {
        self.left.as_ref().or(self.right.as_ref()).map(|m| &*m.rel).unwrap_or(&self.key)
    }
    pub fn side(&self, side: Side) -> Option<&Meta> {
        match side {
            Side::Left => self.left.as_ref(),
            Side::Right => self.right.as_ref(),
        }
    }
}

/// A folder whose contents could not be listed (SYNC-9).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Unreadable {
    pub path: String,
    pub error: String,
}

/// What the comparison learned about one side.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SideInfo {
    pub location: ls_engine::Location,
    pub display_name: String,
    pub endpoint_id: String,
    pub real_directories: bool,
    pub trash: bool,
    pub writable: bool,
    pub case_insensitive: bool,
    pub name_rules: NameRules,
    /// The root folder does not exist.
    pub root_missing: bool,
    /// The root exists but holds nothing at all (before filters).
    pub root_empty: bool,
    /// Files and folders that take part in the comparison.
    pub files: u64,
    pub folders: u64,
    pub bytes: u64,
    /// Items left out by the filters.
    pub excluded: u64,
    /// Symbolic links are not synchronized.
    pub symlinks_skipped: u64,
    pub unreadable: Vec<Unreadable>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Stage {
    Scanning,
    Matching,
    ComparingContent,
    Done,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ScanProgress {
    pub stage: Stage,
    pub left_entries: u64,
    pub right_entries: u64,
    pub content_done: u64,
    pub content_total: u64,
}

pub type ProgressFn<'a> = dyn Fn(&ScanProgress) + Send + Sync + 'a;

/// A progress callback that does nothing.
pub fn no_progress() -> &'static ProgressFn<'static> {
    &|_| {}
}

#[derive(Debug, Clone)]
pub struct CompareOptions {
    /// SYNC-2: in content mode, download files to compare them when the two
    /// sides share no server checksum. When false such files are reported as
    /// unverified and [`Comparison::content_bytes_needed`] says what it would cost.
    pub allow_download: bool,
    /// Folders listed at the same time on a side with real folders.
    pub scan_concurrency: usize,
    /// The clock, for tests. Defaults to the system time.
    pub now_ms: Option<i64>,
}

impl Default for CompareOptions {
    fn default() -> Self {
        Self { allow_download: false, scan_concurrency: 8, now_ms: None }
    }
}

/// The result of comparing one folder pair.
#[derive(Debug, Clone)]
pub struct Comparison {
    pub pair: FolderPair,
    pub left: SideInfo,
    pub right: SideInfo,
    /// Every path that is not equal, in key order.
    pub diffs: Vec<Diff>,
    pub equal_files: u64,
    /// SYNC-5: `(left-only diff, right-only diff)` pairs that are the same
    /// file under two names: one side renamed or moved it.
    pub same_content: Vec<(u32, u32)>,
    /// SYNC-2: bytes that have to be downloaded to finish a content comparison.
    pub content_bytes_needed: u64,
    /// Bytes that were downloaded for the content comparison.
    pub content_bytes_downloaded: u64,
    /// Files whose content could not be compared without a download.
    pub content_unverified: u64,
    pub scanned_at_ms: i64,
    /// Items remembered from earlier runs (0 on a first run).
    pub state_rows: u64,
    /// Paths are matched ignoring letter case.
    pub fold_case: bool,
    pub(crate) decode_names: bool,
    pub(crate) state_pair: Option<i64>,
    /// Equal items whose state record is missing or out of date.
    pub(crate) in_sync: Vec<StateRow>,
    /// Remembered items that no longer exist on either side.
    pub(crate) stale_state: Vec<String>,
}

impl Comparison {
    pub fn side(&self, side: Side) -> &SideInfo {
        match side {
            Side::Left => &self.left,
            Side::Right => &self.right,
        }
    }
    /// Folders that could not be read, on either side.
    pub fn unreadable(&self) -> impl Iterator<Item = (Side, &Unreadable)> {
        let l = self.left.unreadable.iter().map(|u| (Side::Left, u));
        l.chain(self.right.unreadable.iter().map(|u| (Side::Right, u)))
    }
}

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// SYNC-3: are two modification times the same, given the tolerance and the
/// optional one-hour allowance? An unknown time never counts as a difference.
pub fn times_equal(a: Option<i64>, b: Option<i64>, tolerance_ms: i64, ignore_hour_shift: bool) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => {
            let d = (a - b).abs();
            d <= tolerance_ms || (ignore_hour_shift && (d - HOUR_MS).abs() <= tolerance_ms)
        }
        _ => true,
    }
}

// ---------------------------------------------------------------------------
// Scanning one side
// ---------------------------------------------------------------------------

/// How relative paths become matching keys.
#[derive(Clone, Copy)]
struct Keying {
    fold: bool,
    /// Exactly one side has Windows naming rules: substituted characters are
    /// mapped back so both spellings meet (VFS-6).
    decode: bool,
}

impl Keying {
    fn key(self, rel: &str) -> Option<Box<str>> {
        if !self.fold && !self.decode {
            return None;
        }
        let mut s = if self.decode { decode_path(rel) } else { rel.to_string() };
        if self.fold {
            s = s.to_lowercase();
        }
        if s == rel { None } else { Some(s.into()) }
    }
    fn key_owned(self, rel: &str) -> Box<str> {
        self.key(rel).unwrap_or_else(|| rel.into())
    }
}

/// The matching key of a relative path.
pub(crate) fn make_key(rel: &str, fold: bool, decode: bool) -> String {
    Keying { fold, decode }.key_owned(rel).into()
}

fn decode_path(rel: &str) -> String {
    let mut out = String::with_capacity(rel.len());
    for (i, c) in rel.split('/').enumerate() {
        if i > 0 {
            out.push('/');
        }
        out.push_str(&NameRules::Windows.decode(c));
    }
    out
}

fn parent_of(rel: &str) -> &str {
    rel.rfind('/').map(|i| &rel[..i]).unwrap_or("")
}

struct Item {
    key: Option<Box<str>>,
    meta: Meta,
}

impl Item {
    fn key(&self) -> &str {
        self.key.as_deref().unwrap_or(&self.meta.rel)
    }
}

#[derive(Default)]
struct SideScan {
    items: Vec<Item>,
    unreadable: Vec<Unreadable>,
    /// Keys of folders that hold something the comparison does not see.
    holds_hidden: HashSet<Box<str>>,
    root_missing: bool,
    raw_entries: u64,
    files: u64,
    folders: u64,
    bytes: u64,
    excluded: u64,
    symlinks: u64,
}

struct Scanner<'a> {
    root: &'a VPath,
    filter: &'a FilterSet,
    keying: Keying,
    /// Relative folders to leave out entirely (a versions folder inside the root).
    skip: &'a [String],
    verdicts: HashMap<Box<str>, DirVerdict>,
    out: SideScan,
}

impl Scanner<'_> {
    fn verdict(&mut self, dir: &str) -> DirVerdict {
        if dir.is_empty() {
            return DirVerdict::default();
        }
        if let Some(v) = self.verdicts.get(dir) {
            return *v;
        }
        let parent = self.verdict(parent_of(dir));
        let v = self.filter.dir_verdict(parent, dir);
        self.verdicts.insert(dir.into(), v);
        v
    }

    fn mark_hidden(&mut self, mut dir: &str) {
        while !dir.is_empty() {
            if !self.out.holds_hidden.insert(self.keying.key_owned(dir)) {
                break;
            }
            dir = parent_of(dir);
        }
    }

    /// Take one listed entry. Returns the relative path of a folder to descend into.
    fn accept(&mut self, e: Entry) -> Option<Box<str>> {
        let rel_path = e.path.strip_prefix(self.root)?;
        let rel = rel_path.as_str();
        if rel.is_empty() {
            return None;
        }
        // Our own bookkeeping files are invisible.
        if !rel.contains('/') && (rel == LOCK_FILE_NAME || rel == STATE_FILE_NAME) {
            return None;
        }
        if self.skip.iter().any(|s| {
            rel == s || (rel.len() > s.len() && rel.starts_with(s.as_str()) && rel.as_bytes()[s.len()] == b'/')
        }) {
            return None;
        }
        self.out.raw_entries += 1;
        let parent = parent_of(rel);
        match e.kind {
            EntryKind::Symlink => {
                self.out.symlinks += 1;
                self.mark_hidden(parent);
                None
            }
            EntryKind::Dir => {
                let v = self.verdict(rel);
                if v.excluded {
                    self.out.excluded += 1;
                    self.mark_hidden(parent);
                    return None;
                }
                let rel: Box<str> = rel.into();
                if self.filter.dir_listed(v) {
                    self.out.folders += 1;
                    self.out.items.push(Item { key: self.keying.key(&rel), meta: Meta::from_entry(rel.clone(), e) });
                }
                Some(rel)
            }
            EntryKind::File => {
                let pv = self.verdict(parent);
                if self.filter.file_passes(pv, rel, e.size, e.mtime_ms) {
                    self.out.files += 1;
                    self.out.bytes += e.size;
                    let rel: Box<str> = rel.into();
                    self.out.items.push(Item { key: self.keying.key(&rel), meta: Meta::from_entry(rel, e) });
                } else {
                    self.out.excluded += 1;
                    self.mark_hidden(parent);
                }
                None
            }
        }
    }
}

struct ScanEnv<'a> {
    backend: &'a DynBackend,
    real_directories: bool,
    concurrency: usize,
    counter: &'a AtomicU64,
    tick: &'a (dyn Fn() + Send + Sync),
    cancel: &'a CancellationToken,
}

async fn list_dir(b: DynBackend, abs: VPath, rel: Box<str>) -> (Box<str>, ls_vfs::Result<Vec<Entry>>) {
    let r = patiently(|| ls_vfs::list_all(b.as_ref(), &abs, false)).await;
    (rel, r)
}

/// Repeat a read-only call that fails for a reason that may pass. Without this a moment of trouble
/// takes a whole folder out of the run, or a file out of the record of what is in step.
pub(crate) async fn patiently<T, F: Future<Output = ls_vfs::Result<T>>>(call: impl Fn() -> F) -> ls_vfs::Result<T> {
    let mut wait = std::time::Duration::from_millis(250);
    for _ in 0..4 {
        match call().await {
            Err(e) if e.is_retryable() => {
                tokio::time::sleep(wait.max(std::time::Duration::from_secs(e.retry_after.unwrap_or(0).min(30)))).await;
                wait *= 2;
            }
            other => return other,
        }
    }
    call().await
}

async fn scan_side(env: ScanEnv<'_>, mut sc: Scanner<'_>) -> Result<SideScan> {
    let root_err = |e: ls_vfs::Error, name: String| SyncError::Storage(e.context(format!("{name} could not be read")));
    if env.real_directories {
        // Folder by folder, so one unreadable folder does not hide the rest (SYNC-9).
        let mut pending: VecDeque<Box<str>> = VecDeque::new();
        let mut running = FuturesUnordered::new();
        pending.push_back("".into());
        loop {
            while running.len() < env.concurrency.max(1) {
                let Some(rel) = pending.pop_front() else { break };
                let abs = if rel.is_empty() { sc.root.clone() } else { sc.root.join(&rel)? };
                running.push(list_dir(env.backend.clone(), abs, rel));
            }
            let next = tokio::select! {
                biased;
                _ = env.cancel.cancelled() => return Err(SyncError::Cancelled),
                n = running.next() => n,
            };
            let Some((rel, res)) = next else { break };
            match res {
                Ok(entries) => {
                    env.counter.fetch_add(entries.len() as u64, Ordering::Relaxed);
                    for e in entries {
                        if let Some(dir) = sc.accept(e) {
                            pending.push_back(dir);
                        }
                    }
                    (env.tick)();
                }
                Err(e) if e.kind == ErrorKind::Cancelled => return Err(SyncError::Cancelled),
                Err(e) if rel.is_empty() => {
                    if e.kind != ErrorKind::NotFound {
                        return Err(root_err(e, env.backend.display_name()));
                    }
                    sc.out.root_missing = true;
                }
                // The folder vanished while we were looking: there is nothing in it.
                Err(e) if e.kind == ErrorKind::NotFound => {}
                Err(e) => {
                    sc.mark_hidden(&rel);
                    sc.out.unreadable.push(Unreadable { path: rel.into(), error: e.to_string() });
                }
            }
        }
    } else {
        // Object stores list a whole prefix at once; a failure there leaves
        // the listing incomplete in unknown places, so it fails the scan.
        let mut stream = env.backend.list_with_times(sc.root, true);
        loop {
            let next = tokio::select! {
                biased;
                _ = env.cancel.cancelled() => return Err(SyncError::Cancelled),
                n = stream.next() => n,
            };
            match next {
                None => break,
                Some(Ok(batch)) => {
                    env.counter.fetch_add(batch.len() as u64, Ordering::Relaxed);
                    for e in batch {
                        sc.accept(e);
                    }
                    (env.tick)();
                }
                Some(Err(e)) if e.kind == ErrorKind::NotFound && sc.out.raw_entries == 0 => {
                    sc.out.root_missing = true;
                    break;
                }
                Some(Err(e)) if e.kind == ErrorKind::Cancelled => return Err(SyncError::Cancelled),
                Some(Err(e)) => return Err(root_err(e, env.backend.display_name())),
            }
        }
    }
    sc.out.items.sort_unstable_by(|a, b| a.key().cmp(b.key()));
    Ok(sc.out)
}

// ---------------------------------------------------------------------------
// Matching
// ---------------------------------------------------------------------------

struct Rules {
    compare: CompareBy,
    tolerance_ms: i64,
    hour_shift: bool,
}

impl Rules {
    /// Is this side exactly as it was when last synchronized?
    fn unchanged(&self, m: &Meta, s: &SideState, was_dir: bool) -> bool {
        if m.is_dir || was_dir {
            return m.is_dir == was_dir;
        }
        m.size == s.size
            && match (m.mtime_ms, s.mtime_ms) {
                (Some(a), Some(b)) => {
                    a == b || (self.hour_shift && ((a - b).abs() - HOUR_MS).abs() <= self.tolerance_ms)
                }
                (None, None) => true,
                _ => false,
            }
    }
}

fn sums_equal(a: &Checksum, b: &Checksum) -> bool {
    a.kind == b.kind && a.hex.eq_ignore_ascii_case(&b.hex)
}

struct Merger<'a> {
    rules: Rules,
    /// Folder keys under which nothing may be touched.
    blocked: HashMap<Box<str>, Blocked>,
    hidden_left: &'a HashSet<Box<str>>,
    hidden_right: &'a HashSet<Box<str>>,
    diffs: Vec<Diff>,
    in_sync: Vec<StateRow>,
    stale: Vec<String>,
    equal_files: u64,
    /// Folders present on both sides under different spellings: key to (left, right).
    spelling: HashMap<Box<str>, (Box<str>, Box<str>)>,
    /// Diffs waiting for a content comparison.
    pending_content: Vec<usize>,
    /// SYNC-5 by file id: a remembered file that vanished from one side,
    /// keyed by the id it had there, with the diff of its surviving twin.
    vanished_left: HashMap<String, (usize, SideState)>,
    vanished_right: HashMap<String, (usize, SideState)>,
}

impl Merger<'_> {
    fn blocked_for(&self, key: &str) -> Option<Blocked> {
        if self.blocked.is_empty() {
            return None;
        }
        let mut k = parent_of(key);
        while !k.is_empty() {
            if let Some(b) = self.blocked.get(k) {
                return Some(*b);
            }
            k = parent_of(k);
        }
        // An unreadable folder itself is as unknown as its contents.
        self.blocked.get(key).copied().filter(|b| *b == Blocked::UnreadableFolder)
    }

    fn push(&mut self, key: Box<str>, category: Category, left: Option<Meta>, right: Option<Meta>, baseline: Baseline) {
        let is_dir = left.as_ref().or(right.as_ref()).is_some_and(|m| m.is_dir);
        let blocked = self.blocked_for(&key);
        let keep_left = is_dir && self.hidden_left.contains(&key);
        let keep_right = is_dir && self.hidden_right.contains(&key);
        self.diffs.push(Diff {
            key,
            is_dir,
            category,
            left,
            right,
            baseline,
            blocked,
            unverified: false,
            keep_left,
            keep_right,
            left_target: None,
            right_target: None,
            renamed_for_target: false,
        });
    }

    fn one(&mut self, key: Box<str>, l: Option<Meta>, r: Option<Meta>, st: Option<StateRow>) {
        match (l, r) {
            (None, None) => {
                if st.is_some() && self.blocked_for(&key).is_none() {
                    self.stale.push(key.into());
                }
            }
            (Some(l), None) => {
                let baseline = match &st {
                    None => Baseline::None,
                    Some(s) => {
                        let left_changed = !self.rules.unchanged(&l, &s.left, s.is_dir);
                        if !left_changed
                            && !l.is_dir
                            && let Some(id) = &s.right.file_id
                        {
                            self.vanished_right.insert(id.clone(), (self.diffs.len(), s.right.clone()));
                        }
                        Baseline::Known { left_changed, right_changed: true }
                    }
                };
                self.push(key, Category::LeftOnly, Some(l), None, baseline);
            }
            (None, Some(r)) => {
                let baseline = match &st {
                    None => Baseline::None,
                    Some(s) => {
                        let right_changed = !self.rules.unchanged(&r, &s.right, s.is_dir);
                        if !right_changed
                            && !r.is_dir
                            && let Some(id) = &s.left.file_id
                        {
                            self.vanished_left.insert(id.clone(), (self.diffs.len(), s.left.clone()));
                        }
                        Baseline::Known { left_changed: true, right_changed }
                    }
                };
                self.push(key, Category::RightOnly, None, Some(r), baseline);
            }
            (Some(l), Some(r)) => self.both(key, l, r, st),
        }
    }

    fn both(&mut self, key: Box<str>, l: Meta, r: Meta, st: Option<StateRow>) {
        if l.is_dir != r.is_dir {
            self.push(key.clone(), Category::Conflict, Some(l), Some(r), Baseline::None);
            if let Some(d) = self.diffs.last_mut()
                && d.blocked.is_none()
            {
                d.blocked = Some(Blocked::FileVersusFolder);
            }
            self.blocked.entry(key).or_insert(Blocked::InsideFileVersusFolder);
            return;
        }
        if l.is_dir {
            if l.rel != r.rel {
                self.spelling.insert(key.clone(), (l.rel.clone(), r.rel.clone()));
            }
            if st.as_ref().is_none_or(|s| !s.is_dir) {
                self.in_sync.push(StateRow { path: key.into(), is_dir: true, left: l.state(), right: r.state() });
            }
            return;
        }
        let known = st
            .as_ref()
            .map(|s| (self.rules.unchanged(&l, &s.left, s.is_dir), self.rules.unchanged(&r, &s.right, s.is_dir)));
        let rules = &self.rules;
        let time_eq = times_equal(l.mtime_ms, r.mtime_ms, rules.tolerance_ms, rules.hour_shift);
        let mut pending = false;
        let category = match rules.compare {
            // Two files that were synchronized and have not changed since are
            // equal even if their clocks disagree (a side that cannot keep
            // modification times would otherwise be copied again every run).
            CompareBy::TimeAndSize if known == Some((true, true)) => Category::Equal,
            CompareBy::TimeAndSize => match (time_eq, l.size == r.size) {
                (true, true) => Category::Equal,
                (true, false) => Category::Different,
                (false, _) if l.mtime_ms > r.mtime_ms => Category::LeftNewer,
                (false, _) => Category::RightNewer,
            },
            CompareBy::Size if l.size == r.size => Category::Equal,
            CompareBy::Size => Category::Different,
            CompareBy::Content if l.size != r.size => Category::Different,
            CompareBy::Content => match (&l.checksum, &r.checksum) {
                (Some(a), Some(b)) if a.kind == b.kind => {
                    if sums_equal(a, b) {
                        Category::Equal
                    } else {
                        Category::Different
                    }
                }
                _ if l.size == 0 => Category::Equal,
                _ => {
                    pending = true;
                    Category::Conflict
                }
            },
        };
        if category == Category::Equal {
            self.equal_files += 1;
            let fresh = st.as_ref().is_some_and(|s| !s.is_dir && s.left == l.state() && s.right == r.state());
            if !fresh {
                self.in_sync.push(StateRow { path: key.into(), is_dir: false, left: l.state(), right: r.state() });
            }
            return;
        }
        let baseline = match known {
            None => Baseline::None,
            Some((lu, ru)) => Baseline::Known { left_changed: !lu, right_changed: !ru },
        };
        if pending {
            self.pending_content.push(self.diffs.len());
        }
        self.push(key, category, Some(l), Some(r), baseline);
    }
}

fn merge(
    mut left: Vec<Item>,
    mut right: Vec<Item>,
    cursor: &mut dyn StateCursor,
    m: &mut Merger<'_>,
    cancel: &CancellationToken,
) -> Result<()> {
    let mut li = 0usize;
    let mut ri = 0usize;
    let mut st = cursor.next_row()?;
    let mut steps = 0u32;
    loop {
        steps = steps.wrapping_add(1);
        if steps.is_multiple_of(65_536) && cancel.is_cancelled() {
            return Err(SyncError::Cancelled);
        }
        let lk = left.get(li).map(|i| i.key());
        let rk = right.get(ri).map(|i| i.key());
        let sk = st.as_ref().map(|s| s.path.as_str());
        let Some(min) = [lk, rk, sk].into_iter().flatten().min() else { break };
        let (take_l, take_r, take_s) = (lk == Some(min), rk == Some(min), sk == Some(min));
        let key: Box<str> = min.into();
        let take = |v: &mut Vec<Item>, i: &mut usize| -> (Meta, Vec<Meta>) {
            let blank = |it: &mut Item| {
                std::mem::replace(
                    &mut it.meta,
                    Meta { rel: "".into(), is_dir: false, size: 0, mtime_ms: None, file_id: None, checksum: None },
                )
            };
            let first = blank(&mut v[*i]);
            *i += 1;
            // More names on this side with the same key cannot be told apart on the other side.
            let mut extra = Vec::new();
            while v.get(*i).is_some_and(|n| n.key() == &*key) {
                extra.push(blank(&mut v[*i]));
                *i += 1;
            }
            (first, extra)
        };
        let (l, l_extra) = if take_l { take(&mut left, &mut li) } else { (blank_meta(), vec![]) };
        let (r, r_extra) = if take_r { take(&mut right, &mut ri) } else { (blank_meta(), vec![]) };
        let row = if take_s {
            let cur = st.take();
            st = cursor.next_row()?;
            cur
        } else {
            None
        };
        let collided = !l_extra.is_empty() || !r_extra.is_empty();
        let before = m.diffs.len();
        if collided {
            // Never guess which of the look-alike names pairs with the other side.
            if take_l {
                m.push(key.clone(), Category::Conflict, Some(l), None, Baseline::None);
            }
            if take_r {
                m.push(key.clone(), Category::Conflict, None, Some(r), Baseline::None);
            }
            for x in l_extra {
                m.push(key.clone(), Category::Conflict, Some(x), None, Baseline::None);
            }
            for x in r_extra {
                m.push(key.clone(), Category::Conflict, None, Some(x), Baseline::None);
            }
            for d in &mut m.diffs[before..] {
                d.blocked.get_or_insert(Blocked::NameCollision);
            }
            m.blocked.entry(key).or_insert(Blocked::NameCollision);
        } else {
            m.one(key, take_l.then_some(l), take_r.then_some(r), row);
        }
    }
    Ok(())
}

fn blank_meta() -> Meta {
    Meta { rel: "".into(), is_dir: false, size: 0, mtime_ms: None, file_id: None, checksum: None }
}

// ---------------------------------------------------------------------------
// Content comparison
// ---------------------------------------------------------------------------

enum ContentVerdict {
    Equal,
    Different,
    /// Not compared: a download of this many bytes would be needed.
    NeedsDownload(u64),
}

struct ContentJob<'a> {
    left: &'a DynBackend,
    right: &'a DynBackend,
    common: Option<ChecksumKind>,
    allow_download: bool,
    downloaded: &'a AtomicU64,
}

impl ContentJob<'_> {
    async fn check(&self, lp: &VPath, rp: &VPath, size: u64) -> ContentVerdict {
        if let Some(kind) = self.common
            && let (Ok(Some(a)), Ok(Some(b))) =
                tokio::join!(self.left.checksum(lp, kind), self.right.checksum(rp, kind))
        {
            return if sums_equal(&a, &b) { ContentVerdict::Equal } else { ContentVerdict::Different };
        }
        let cost = size.saturating_mul(2);
        if !self.allow_download {
            return ContentVerdict::NeedsDownload(cost);
        }
        match patiently(|| self.bytes_equal(lp, rp, size)).await {
            Ok(true) => ContentVerdict::Equal,
            Ok(false) => ContentVerdict::Different,
            // A read failure leaves the question open rather than guessing.
            Err(_) => ContentVerdict::NeedsDownload(cost),
        }
    }

    async fn bytes_equal(&self, lp: &VPath, rp: &VPath, size: u64) -> ls_vfs::Result<bool> {
        let pin = VersionPin::none();
        let (a, b) = tokio::join!(self.left.read_range(lp, 0..size, &pin), self.right.read_range(rp, 0..size, &pin));
        let (mut a, mut b) = (a?, b?);
        let (mut ba, mut bb) = (bytes::Bytes::new(), bytes::Bytes::new());
        let mut seen = 0u64;
        loop {
            if ba.is_empty() {
                ba = match a.next().await {
                    Some(c) => c?,
                    None => bytes::Bytes::new(),
                };
            }
            if bb.is_empty() {
                bb = match b.next().await {
                    Some(c) => c?,
                    None => bytes::Bytes::new(),
                };
            }
            if ba.is_empty() || bb.is_empty() {
                return Ok(ba.is_empty() && bb.is_empty() && seen == size);
            }
            let n = ba.len().min(bb.len());
            if ba[..n] != bb[..n] {
                return Ok(false);
            }
            seen += n as u64;
            self.downloaded.fetch_add(2 * n as u64, Ordering::Relaxed);
            ba = ba.slice(n..);
            bb = bb.slice(n..);
        }
    }
}

// ---------------------------------------------------------------------------
// Target names (VFS-6) and move detection (SYNC-5)
// ---------------------------------------------------------------------------

struct Naming<'a> {
    left_rules: NameRules,
    right_rules: NameRules,
    substitute: bool,
    spelling: &'a HashMap<Box<str>, (Box<str>, Box<str>)>,
}

impl Naming<'_> {
    /// The relative path `src_rel` (on the other side) gets on `to`.
    /// `Ok(None)` means "the same spelling".
    fn target(&self, to: Side, key: &str, src_rel: &str) -> std::result::Result<(Option<Box<str>>, bool), Blocked> {
        let (from_rules, to_rules) = match to {
            Side::Right => (self.left_rules, self.right_rules),
            Side::Left => (self.right_rules, self.left_rules),
        };
        let one_windows = (from_rules == NameRules::Windows) != (to_rules == NameRules::Windows);
        let encode = one_windows && to_rules == NameRules::Windows;
        if self.spelling.is_empty() && !one_windows {
            return Ok((None, false));
        }
        let comps: Vec<&str> = src_rel.split('/').collect();
        let mut out = String::with_capacity(src_rel.len());
        let mut start = 0;
        if !self.spelling.is_empty() {
            // Reuse the spelling of the deepest folder that already exists there.
            let mut k = parent_of(key);
            let mut depth = comps.len().saturating_sub(1);
            while !k.is_empty() && depth > 0 {
                if let Some((l, r)) = self.spelling.get(k) {
                    out.push_str(if to == Side::Left { l } else { r });
                    start = depth;
                    break;
                }
                k = parent_of(k);
                depth -= 1;
            }
        }
        let mut renamed = false;
        for c in &comps[start..] {
            if !out.is_empty() {
                out.push('/');
            }
            if !one_windows {
                out.push_str(c);
                continue;
            }
            let plain = NameRules::Windows.decode(c);
            if !encode || NameRules::Windows.is_legal(&plain) {
                out.push_str(&plain);
            } else if self.substitute {
                renamed = true;
                out.push_str(&NameRules::Windows.encode(&plain));
            } else {
                return Err(Blocked::IllegalName);
            }
        }
        Ok((if out == src_rel { None } else { Some(out.into()) }, renamed))
    }
}

fn link_moves(
    diffs: &[Diff],
    m_left: HashMap<String, (usize, SideState)>,
    m_right: HashMap<String, (usize, SideState)>,
    rules: &Rules,
) -> Vec<(u32, u32)> {
    let mut links: Vec<(u32, u32)> = Vec::new();
    let mut used: HashSet<usize> = HashSet::new();
    let free = |d: &Diff| !d.is_dir && d.blocked.is_none() && !d.unverified;
    // By file id: a new name on one side carries the id of a remembered file
    // that vanished there, and that file's twin is untouched on the other side.
    for (i, d) in diffs.iter().enumerate() {
        if !free(d) || d.baseline != Baseline::None {
            continue;
        }
        let (own, vanished) = match d.category {
            Category::LeftOnly => (d.left.as_ref(), &m_left),
            Category::RightOnly => (d.right.as_ref(), &m_right),
            _ => continue,
        };
        let Some(own) = own else { continue };
        let Some(id) = &own.file_id else { continue };
        let Some((twin, was)) = vanished.get(&**id) else { continue };
        if used.contains(twin) || !free(&diffs[*twin]) || !rules.unchanged(own, was, false) {
            continue;
        }
        used.insert(i);
        used.insert(*twin);
        links.push(if d.category == Category::LeftOnly { (i as u32, *twin as u32) } else { (*twin as u32, i as u32) });
    }
    // By size and checksum, where the listings already carry checksums.
    let mut by_sum: HashMap<(u64, ChecksumKind, String), Vec<usize>> = HashMap::new();
    let sum_key =
        |m: &Meta| m.checksum.as_ref().filter(|_| m.size > 0).map(|c| (m.size, c.kind, c.hex.to_ascii_lowercase()));
    for (i, d) in diffs.iter().enumerate() {
        if d.category == Category::RightOnly
            && free(d)
            && !used.contains(&i)
            && let Some(k) = d.right.as_ref().and_then(sum_key)
        {
            by_sum.entry(k).or_default().push(i);
        }
    }
    if !by_sum.is_empty() {
        for (i, d) in diffs.iter().enumerate() {
            if d.category == Category::LeftOnly
                && free(d)
                && !used.contains(&i)
                && let Some(k) = d.left.as_ref().and_then(sum_key)
                && let Some(twin) = by_sum.get_mut(&k).and_then(|v| v.pop())
            {
                used.insert(i);
                links.push((i as u32, twin as u32));
            }
        }
    }
    links.sort_unstable();
    links
}

// ---------------------------------------------------------------------------
// The comparison
// ---------------------------------------------------------------------------

fn side_info(location: &ls_engine::Location, b: &DynBackend, caps: &ls_vfs::Capabilities, s: &SideScan) -> SideInfo {
    SideInfo {
        location: location.clone(),
        display_name: b.display_name(),
        endpoint_id: b.endpoint_id(),
        real_directories: caps.real_directories,
        trash: caps.trash,
        writable: caps.writable,
        case_insensitive: caps.case_insensitive,
        name_rules: caps.name_rules,
        root_missing: s.root_missing,
        root_empty: !s.root_missing && s.raw_entries == 0,
        files: s.files,
        folders: s.folders,
        bytes: s.bytes,
        excluded: s.excluded,
        symlinks_skipped: s.symlinks,
        unreadable: s.unreadable.clone(),
    }
}

/// A folder inside `root` on the same remote, as a relative path.
fn inside(root: &ls_engine::Location, folder: &ls_engine::Location) -> Option<String> {
    if root.remote != folder.remote {
        return None;
    }
    let rel = folder.path.strip_prefix(&root.path)?;
    (!rel.is_root()).then(|| rel.as_str().to_string())
}

/// Scan both sides of `pair` and classify every path.
///
/// `state` is the state database; pass `None` to compare without one (then a
/// two-way plan treats every one-sided item as new). Nothing is written to it.
#[allow(clippy::too_many_arguments)]
pub async fn compare(
    job: &SyncJob,
    pair: &FolderPair,
    left: DynBackend,
    right: DynBackend,
    state: Option<&StateDb>,
    opts: &CompareOptions,
    progress: &ProgressFn<'_>,
    cancel: &CancellationToken,
) -> Result<Comparison> {
    let now = opts.now_ms.unwrap_or_else(now_ms);
    // Two remotes can be one account with different start folders.
    if ls_vfs::is_within(&*left, &pair.left.path, &*right, &pair.right.path)
        || ls_vfs::is_within(&*right, &pair.right.path, &*left, &pair.left.path)
    {
        return Err(SyncError::Config(format!(
            "In the job \"{}\", {} and {} overlap. Choose two separate folders.",
            job.name, pair.left, pair.right
        )));
    }
    let filter = FilterSet::compile(&job.filters, now)?;
    let lcaps = left.capabilities().clone();
    let rcaps = right.capabilities().clone();
    let fold = lcaps.case_insensitive || rcaps.case_insensitive;
    let keying =
        Keying { fold, decode: (lcaps.name_rules == NameRules::Windows) != (rcaps.name_rules == NameRules::Windows) };
    let (mut skip_left, mut skip_right) = (Vec::new(), Vec::new());
    if let DeletionPolicy::Versioning { folder, .. } = &job.deleted {
        skip_left.extend(inside(&pair.left, folder));
        skip_right.extend(inside(&pair.right, folder));
    }

    let (lcount, rcount) = (AtomicU64::new(0), AtomicU64::new(0));
    let report = |stage: Stage, done: u64, total: u64| {
        progress(&ScanProgress {
            stage,
            left_entries: lcount.load(Ordering::Relaxed),
            right_entries: rcount.load(Ordering::Relaxed),
            content_done: done,
            content_total: total,
        })
    };
    let tick = || report(Stage::Scanning, 0, 0);
    let scanner = |root, skip| Scanner {
        root,
        filter: &filter,
        keying,
        skip,
        verdicts: HashMap::new(),
        out: SideScan::default(),
    };
    let env = |backend, real_directories, counter| ScanEnv {
        backend,
        real_directories,
        concurrency: opts.scan_concurrency,
        counter,
        tick: &tick,
        cancel,
    };
    let (ls, rs) = tokio::join!(
        scan_side(env(&left, lcaps.real_directories, &lcount), scanner(&pair.left.path, &skip_left)),
        scan_side(env(&right, rcaps.real_directories, &rcount), scanner(&pair.right.path, &skip_right)),
    );
    let (mut ls, mut rs) = (ls?, rs?);
    report(Stage::Matching, 0, 0);

    let mut state_pair = None;
    let mut state_rows = 0;
    if let Some(db) = state {
        let id = db.pair_id(pair, fold)?;
        if job.state_beside_data && !ls.root_missing {
            db.import_beside(id, fold, left.as_ref(), &pair.left.path).await?;
        }
        state_rows = db.count(id)?;
        state_pair = Some(id);
    }

    let rules = Rules { compare: job.compare, tolerance_ms: job.tolerance_ms(), hour_shift: job.ignore_one_hour_shift };
    let mut blocked: HashMap<Box<str>, Blocked> = HashMap::new();
    for u in ls.unreadable.iter().chain(rs.unreadable.iter()) {
        blocked.insert(keying.key_owned(&u.path), Blocked::UnreadableFolder);
    }
    let left_info = side_info(&pair.left, &left, &lcaps, &ls);
    let right_info = side_info(&pair.right, &right, &rcaps, &rs);
    let mut m = Merger {
        rules,
        blocked,
        hidden_left: &ls.holds_hidden,
        hidden_right: &rs.holds_hidden,
        diffs: Vec::new(),
        in_sync: Vec::new(),
        stale: Vec::new(),
        equal_files: 0,
        spelling: HashMap::new(),
        pending_content: Vec::new(),
        vanished_left: HashMap::new(),
        vanished_right: HashMap::new(),
    };
    let (litems, ritems) = (std::mem::take(&mut ls.items), std::mem::take(&mut rs.items));
    match (state, state_pair) {
        (Some(db), Some(id)) if state_rows > 0 => db.with_rows(id, |cur| merge(litems, ritems, cur, &mut m, cancel))?,
        _ => merge(litems, ritems, &mut NoState, &mut m, cancel)?,
    }
    let Merger {
        rules,
        mut diffs,
        mut in_sync,
        stale,
        mut equal_files,
        spelling,
        pending_content,
        vanished_left,
        vanished_right,
        ..
    } = m;

    // SYNC-2: content comparison for same-size files without listed checksums.
    let (mut needed, mut unverified) = (0u64, 0u64);
    let downloaded = AtomicU64::new(0);
    if !pending_content.is_empty() {
        let total = pending_content.len() as u64;
        let common = lcaps.checksums.iter().copied().find(|k| rcaps.checksums.contains(k));
        let cj = ContentJob {
            left: &left,
            right: &right,
            common,
            allow_download: opts.allow_download,
            downloaded: &downloaded,
        };
        let (lroot, rroot) = (&pair.left.path, &pair.right.path);
        let cj = &cj;
        let work = pending_content.iter().map(|&i| {
            let d = &diffs[i];
            let (lrel, rrel, size) =
                (d.rel(Side::Left).to_string(), d.rel(Side::Right).to_string(), d.left.as_ref().map_or(0, |m| m.size));
            async move {
                let verdict = match (lroot.join(&lrel), rroot.join(&rrel)) {
                    (Ok(lp), Ok(rp)) => cj.check(&lp, &rp, size).await,
                    _ => ContentVerdict::NeedsDownload(size.saturating_mul(2)),
                };
                (i, verdict)
            }
        });
        let mut results = futures::stream::iter(work).buffer_unordered(8);
        let mut verdicts = Vec::with_capacity(pending_content.len());
        let mut done = 0;
        loop {
            let next = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(SyncError::Cancelled),
                n = results.next() => n,
            };
            let Some(v) = next else { break };
            verdicts.push(v);
            done += 1;
            report(Stage::ComparingContent, done, total);
        }
        drop(results);
        let mut equal: HashSet<usize> = HashSet::new();
        for (i, v) in verdicts {
            let d = &mut diffs[i];
            match v {
                ContentVerdict::Equal => {
                    equal.insert(i);
                    equal_files += 1;
                    if let (Some(l), Some(r)) = (&d.left, &d.right) {
                        in_sync.push(StateRow {
                            path: d.key.to_string(),
                            is_dir: false,
                            left: l.state(),
                            right: r.state(),
                        });
                    }
                }
                ContentVerdict::Different => d.category = Category::Different,
                ContentVerdict::NeedsDownload(n) => {
                    needed += n;
                    unverified += 1;
                    d.unverified = true;
                }
            }
        }
        if !equal.is_empty() {
            let mut i = 0;
            diffs.retain(|_| {
                i += 1;
                !equal.contains(&(i - 1))
            });
        }
    }

    // Where one-sided items would be created on the other side.
    let naming = Naming {
        left_rules: lcaps.name_rules,
        right_rules: rcaps.name_rules,
        substitute: job.substitute_illegal_names,
        spelling: &spelling,
    };
    for d in &mut diffs {
        let (to, src) = match (&d.left, &d.right) {
            (Some(l), None) => (Side::Right, &l.rel),
            (None, Some(r)) => (Side::Left, &r.rel),
            _ => continue,
        };
        match naming.target(to, &d.key, src) {
            Ok((target, renamed)) => {
                d.renamed_for_target = renamed;
                match to {
                    Side::Left => d.left_target = target,
                    Side::Right => d.right_target = target,
                }
            }
            Err(b) => {
                d.blocked.get_or_insert(b);
            }
        }
    }

    // The content pass may have removed rows, so the id-based hints recorded
    // during matching are only usable when it did not run.
    let same_content = if !job.detect_moves {
        Vec::new()
    } else if pending_content.is_empty() {
        link_moves(&diffs, vanished_left, vanished_right, &rules)
    } else {
        link_moves(&diffs, HashMap::new(), HashMap::new(), &rules)
    };
    report(Stage::Done, 0, 0);

    Ok(Comparison {
        pair: pair.clone(),
        left: left_info,
        right: right_info,
        diffs,
        equal_files,
        same_content,
        content_bytes_needed: needed,
        content_bytes_downloaded: downloaded.load(Ordering::Relaxed),
        content_unverified: unverified,
        scanned_at_ms: now,
        state_rows,
        fold_case: fold,
        decode_names: keying.decode,
        state_pair,
        in_sync,
        stale_state: stale,
    })
}
