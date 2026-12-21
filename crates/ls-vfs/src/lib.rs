//! Lumiere Sync virtual filesystem layer.
//!
//! Every storage system implements [`Backend`] and *declares* what it can do
//! through [`Capabilities`]. Code above this crate picks strategies from those
//! capabilities and must never branch on a protocol name (spec §4.1).

mod error;
pub mod ops;
mod path;

pub use error::{Error, ErrorKind, Result};
pub use path::{NameRules, VPath, check_untrusted_name};

use async_trait::async_trait;
use bytes::Bytes;
use futures::stream::BoxStream;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::Arc;

pub type ByteStream = BoxStream<'static, Result<Bytes>>;
/// Listings arrive in batches so the UI can render before a listing completes (UI-3).
pub type EntryStream = BoxStream<'static, Result<Vec<Entry>>>;
pub type DynBackend = Arc<dyn Backend>;

/// Metadata key marking an entry whose size the source did not reveal
/// (e.g. a chunked HTTP response). Such files transfer as one stream.
pub const META_SIZE_UNKNOWN: &str = "ls-size-unknown";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EntryKind {
    File,
    Dir,
    Symlink,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ChecksumKind {
    Blake3,
    Md5,
    Sha1,
    Sha256,
    Crc32c,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Checksum {
    pub kind: ChecksumKind,
    /// Lower-case hex.
    pub hex: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub path: VPath,
    pub kind: EntryKind,
    pub size: u64,
    /// Milliseconds since the Unix epoch.
    pub mtime_ms: Option<i64>,
    pub etag: Option<String>,
    pub version_id: Option<String>,
    /// Stable identity on the device (inode / file index), for move detection (SYNC-5).
    pub file_id: Option<String>,
    pub checksum: Option<Checksum>,
    pub content_type: Option<String>,
    pub link_target: Option<String>,
    pub unix_mode: Option<u32>,
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
}

impl Entry {
    pub fn new(path: VPath, kind: EntryKind, size: u64) -> Self {
        Self {
            path,
            kind,
            size,
            mtime_ms: None,
            etag: None,
            version_id: None,
            file_id: None,
            checksum: None,
            content_type: None,
            link_target: None,
            unix_mode: None,
            metadata: BTreeMap::new(),
        }
    }
    pub fn file(path: VPath, size: u64) -> Self {
        Self::new(path, EntryKind::File, size)
    }
    pub fn dir(path: VPath) -> Self {
        Self::new(path, EntryKind::Dir, 0)
    }
    pub fn is_dir(&self) -> bool {
        self.kind == EntryKind::Dir
    }
    pub fn is_file(&self) -> bool {
        self.kind == EntryKind::File
    }
    pub fn name(&self) -> &str {
        self.path.name()
    }
    pub fn with_mtime(mut self, ms: Option<i64>) -> Self {
        self.mtime_ms = ms;
        self
    }
}

/// Identifies one version of an object so every segment of a transfer, and the
/// final delete of a move, refer to the same bytes (XFER-2, REN-3).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionPin {
    pub etag: Option<String>,
    pub version_id: Option<String>,
    pub size: Option<u64>,
    pub mtime_ms: Option<i64>,
}

impl VersionPin {
    pub fn none() -> Self {
        Self::default()
    }
    pub fn from_entry(e: &Entry) -> Self {
        Self { etag: e.etag.clone(), version_id: e.version_id.clone(), size: Some(e.size), mtime_ms: e.mtime_ms }
    }
    /// A pin is strong when the server gave us a validator, not just size+mtime.
    pub fn is_strong(&self) -> bool {
        self.version_id.is_some() || self.etag.as_deref().is_some_and(|e| !e.starts_with("W/"))
    }
    pub fn is_empty(&self) -> bool {
        self.etag.is_none() && self.version_id.is_none() && self.size.is_none() && self.mtime_ms.is_none()
    }
    /// Does `e` still look like the pinned version? Compares the strongest
    /// validators both sides have.
    pub fn matches(&self, e: &Entry) -> bool {
        if let (Some(a), Some(b)) = (&self.version_id, &e.version_id) {
            return a == b;
        }
        if let (Some(a), Some(b)) = (&self.etag, &e.etag) {
            return a == b;
        }
        if let Some(s) = self.size
            && s != e.size
        {
            return false;
        }
        match (self.mtime_ms, e.mtime_ms) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RenameSupport {
    /// Files and folders rename natively.
    Atomic,
    /// One object at a time can be moved server-side; folders are emulated.
    PerObject,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopyLimits {
    /// Largest object a single server-side copy call can handle.
    pub max_single: Option<u64>,
    /// Backend splits larger copies itself (e.g. UploadPartCopy).
    pub multipart_copy: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartLimits {
    pub min_part: u64,
    pub max_part: u64,
    pub max_parts: u32,
    /// Preferred alignment (Storj: 64 MiB segments), 0 for none.
    pub align: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ParallelWrite {
    /// Any range may be written at any time (local files, SFTP).
    Offset,
    /// Fixed-size parts, any order.
    Multipart(PartLimits),
    /// One sequential stream only.
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MtimeSupport {
    Native,
    /// Stored as object metadata (VFS-3).
    Metadata,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    pub rename: RenameSupport,
    /// Does a native rename silently replace an existing target? (REN-6)
    pub rename_overwrites: bool,
    pub server_copy: Option<CopyLimits>,
    pub range_read: bool,
    pub parallel_write: ParallelWrite,
    /// False for object stores (VFS-1).
    pub real_directories: bool,
    pub set_mtime: MtimeSupport,
    pub checksums: Vec<ChecksumKind>,
    pub versioning: bool,
    pub max_connections_hint: usize,
    /// Can list and be browsed (false for plain HTTP).
    pub browse: bool,
    pub writable: bool,
    /// An upload becomes visible only once complete, so no temp name is needed (SAFE-1).
    pub atomic_put: bool,
    pub name_rules: NameRules,
    pub case_insensitive: bool,
    /// Largest batch accepted by `delete`.
    pub delete_batch: usize,
    /// Deletes can be undone by the OS (recycle bin) (VFS-4).
    pub trash: bool,
    pub share_links: bool,
    /// Making a share link hands the decryption key of the file's folder to a
    /// service of the provider. The user must be told before (UI-6, BE-8).
    pub share_gives_key: bool,
}

/// A public link and when it stops working (UI-6: always show the expiry).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShareLink {
    pub url: String,
    /// Unix milliseconds. The provider may end a link sooner than asked.
    pub expires_ms: i64,
}

impl Capabilities {
    /// Conservative baseline; backends override what they support.
    pub fn minimal() -> Self {
        Self {
            rename: RenameSupport::None,
            rename_overwrites: false,
            server_copy: None,
            range_read: false,
            parallel_write: ParallelWrite::None,
            real_directories: true,
            set_mtime: MtimeSupport::None,
            checksums: vec![],
            versioning: false,
            max_connections_hint: 1,
            browse: true,
            writable: true,
            atomic_put: false,
            name_rules: NameRules::Posix,
            case_insensitive: false,
            delete_batch: 1,
            trash: false,
            share_links: false,
            share_gives_key: false,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct WriteOptions {
    /// Final size if known; enables preallocation and part planning.
    pub size: Option<u64>,
    pub mtime_ms: Option<i64>,
    pub content_type: Option<String>,
    pub metadata: BTreeMap<String, String>,
    /// Replace an existing target when finishing.
    pub overwrite: bool,
    /// State from [`PartWriter::resume_state`] of an interrupted attempt.
    pub resume: Option<serde_json::Value>,
    /// Write straight to the final name (SAFE-1 opt-out).
    pub direct: bool,
    /// Preferred part size for multipart layouts.
    pub part_size: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteLayout {
    Offset,
    /// Each `write_at` must be a whole part at `index * part_size` (last may be short).
    Parts {
        part_size: u64,
    },
    /// Writes must arrive in order, starting at `start`.
    Sequential {
        start: u64,
    },
}

/// An in-progress write. Nothing is visible under the final name until `finish`.
#[async_trait]
pub trait PartWriter: Send + Sync {
    fn layout(&self) -> WriteLayout;
    async fn write_at(&self, offset: u64, data: Bytes) -> Result<()>;
    /// Make everything written so far durable (SAFE-2). The journal records a
    /// range as complete only after this returns.
    async fn sync(&self) -> Result<()>;
    /// Opaque state that lets a later `begin_write` continue this upload.
    fn resume_state(&self) -> Option<serde_json::Value>;
    /// Byte ranges (or part indexes × part size) the backend already holds
    /// after a resume. Empty for a fresh writer.
    fn completed(&self) -> Vec<Range<u64>> {
        vec![]
    }
    async fn finish(self: Box<Self>) -> Result<Entry>;
    /// Give up. `keep_partial` leaves the temp file / upload for a later resume.
    async fn abort(self: Box<Self>, keep_partial: bool) -> Result<()>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteItem {
    pub path: VPath,
    pub is_dir: bool,
    /// Skip the OS recycle bin even where available.
    pub permanent: bool,
}

impl DeleteItem {
    pub fn file(path: VPath) -> Self {
        Self { path, is_dir: false, permanent: true }
    }
    pub fn dir(path: VPath) -> Self {
        Self { path, is_dir: true, permanent: true }
    }
}

/// Do both backends mean the same item by the same path? Only then can one of
/// them rename or copy from one to the other by itself. Two remotes on one
/// account that start in different folders do not.
pub fn same_paths(a: &dyn Backend, b: &dyn Backend) -> bool {
    a.endpoint_id() == b.endpoint_id() && a.full_path(&VPath::root()) == b.full_path(&VPath::root())
}

/// Is `inner` on backend `b` the same item as `outer` on backend `a`, or below
/// it? Sees through two remotes on one account that start in different folders.
pub fn is_within(a: &dyn Backend, outer: &VPath, b: &dyn Backend, inner: &VPath) -> bool {
    if a.endpoint_id() != b.endpoint_id() {
        return false;
    }
    if same_paths(a, b) {
        return inner.starts_with(outer);
    }
    let (outer, inner) = (a.full_path(outer), b.full_path(inner));
    if a.capabilities().case_insensitive || b.capabilities().case_insensitive {
        let lower = |p: &VPath| VPath::parse(&p.as_str().to_lowercase());
        if let (Ok(outer), Ok(inner)) = (lower(&outer), lower(&inner)) {
            return inner.starts_with(&outer);
        }
    }
    inner.starts_with(&outer)
}

/// Do both name one and the same item?
pub fn is_same_item(a: &dyn Backend, pa: &VPath, b: &dyn Backend, pb: &VPath) -> bool {
    is_within(a, pa, b, pb) && is_within(b, pb, a, pa)
}

#[async_trait]
pub trait Backend: Send + Sync + 'static {
    fn capabilities(&self) -> &Capabilities;

    /// Identifies the account/endpoint. Two backends with equal ids can use
    /// server-side copy and native rename between them.
    fn endpoint_id(&self) -> String;

    /// `p` as the account itself names it: below the folder, bucket or prefix this
    /// backend starts in. Backends with equal [`endpoint_id`](Self::endpoint_id)s
    /// reach the same item exactly when their full paths are equal.
    fn full_path(&self, p: &VPath) -> VPath {
        p.clone()
    }

    /// The folder a person should see first, for example the home folder.
    fn start_folder(&self) -> VPath {
        VPath::root()
    }

    /// Short label for messages, e.g. `sftp://host` (never contains secrets).
    fn display_name(&self) -> String;

    async fn stat(&self, p: &VPath) -> Result<Entry>;

    /// List children of `p` (or everything beneath it when `recursive`).
    /// Directories found recursively are included as entries.
    fn list(&self, p: &VPath, recursive: bool) -> EntryStream;

    /// Does `list` give files the same times as `stat`? On S3 it has the time
    /// of the upload, and only `stat` the time of the original file (VFS-3).
    fn lists_real_times(&self) -> bool {
        true
    }

    /// `list`, with the times `stat` gives. May take a request per file.
    fn list_with_times(&self, p: &VPath, recursive: bool) -> EntryStream {
        self.list(p, recursive)
    }

    /// Read `r` of the version identified by `pin`. Fails with
    /// [`ErrorKind::Changed`] if the object no longer matches.
    async fn read_range(&self, p: &VPath, r: Range<u64>, pin: &VersionPin) -> Result<ByteStream>;

    async fn begin_write(&self, p: &VPath, o: WriteOptions) -> Result<Box<dyn PartWriter>>;

    /// Create a directory and any missing parents. Succeeds if it exists.
    async fn mkdir(&self, p: &VPath) -> Result<()>;

    /// Delete items; one result per item. Directories must be empty.
    async fn delete(&self, items: &[DeleteItem]) -> Vec<Result<()>>;

    /// Rename within this backend. With `overwrite == false` the backend must
    /// refuse to replace an existing target when it is able to tell.
    async fn native_rename(&self, _from: &VPath, _to: &VPath, _overwrite: bool) -> Result<()> {
        Err(Error::unsupported("rename"))
    }

    /// Copy inside this backend without the data passing through the client.
    /// `pin`, when not empty, must still match the source or the call fails
    /// with `Changed`. The entry returned describes the copy as the backend
    /// saw it after copying (read from the destination, not derived from the
    /// source): callers use it to verify the copy without another request.
    async fn server_copy(&self, _from: &VPath, _to: &VPath, _pin: &VersionPin) -> Result<Entry> {
        Err(Error::unsupported("server-side copy"))
    }

    /// What a new file or object written at `p` would replace: `None` when
    /// the name is free. The default is a plain `stat`. A store where a name
    /// can be an object and a prefix of others at once answers for the
    /// object only, which takes it one request in place of two.
    async fn stat_object(&self, p: &VPath) -> Result<Option<Entry>> {
        match self.stat(p).await {
            Ok(e) => Ok(Some(e)),
            Err(e) if e.kind == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    async fn checksum(&self, _p: &VPath, _kind: ChecksumKind) -> Result<Option<Checksum>> {
        Ok(None)
    }

    async fn set_mtime(&self, _p: &VPath, _mtime_ms: i64) -> Result<()> {
        Err(Error::unsupported("setting modification time"))
    }

    /// Free bytes available for a write beneath `p`, if knowable (SAFE-6).
    async fn free_space(&self, _p: &VPath) -> Result<Option<u64>> {
        Ok(None)
    }

    /// A time-limited public link (UI-6).
    async fn share_link(&self, _p: &VPath, _expires_secs: u64) -> Result<ShareLink> {
        Err(Error::unsupported("share links"))
    }

    /// Would deleting `p` be refused by retention / object lock? (REN-8)
    async fn delete_blocked(&self, _p: &VPath) -> Result<bool> {
        Ok(false)
    }

    /// Uploads that were started and never finished (XFER-13).
    async fn list_abandoned_uploads(&self) -> Result<Vec<AbandonedUpload>> {
        Ok(vec![])
    }
    async fn abort_abandoned_upload(&self, _u: &AbandonedUpload) -> Result<()> {
        Ok(())
    }

    /// Release pooled connections.
    async fn close(&self) {}
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AbandonedUpload {
    pub path: VPath,
    pub upload_id: String,
    pub started_ms: Option<i64>,
}

/// Helper: `stat` that maps NotFound to `None`.
pub async fn stat_opt(b: &dyn Backend, p: &VPath) -> Result<Option<Entry>> {
    match b.stat(p).await {
        Ok(e) => Ok(Some(e)),
        Err(e) if e.kind == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Helper: collect a whole listing.
pub async fn list_all(b: &dyn Backend, p: &VPath, recursive: bool) -> Result<Vec<Entry>> {
    use futures::StreamExt;
    let mut s = b.list(p, recursive);
    let mut out = Vec::new();
    while let Some(batch) = s.next().await {
        out.extend(batch?);
    }
    Ok(out)
}

/// Helper: read a whole (small) object into memory.
pub async fn read_all(b: &dyn Backend, p: &VPath) -> Result<Vec<u8>> {
    use futures::StreamExt;
    let e = b.stat(p).await?;
    let mut s = b.read_range(p, 0..e.size, &VersionPin::from_entry(&e)).await?;
    let mut out = Vec::with_capacity(e.size as usize);
    while let Some(c) = s.next().await {
        out.extend_from_slice(&c?);
    }
    Ok(out)
}

/// Helper: write a small object in one go.
pub async fn write_all(b: &dyn Backend, p: &VPath, data: Bytes, mut o: WriteOptions) -> Result<Entry> {
    o.size = Some(data.len() as u64);
    let w = b.begin_write(p, o).await?;
    let r = match w.layout() {
        WriteLayout::Parts { part_size } => {
            let mut off = 0usize;
            let mut res = Ok(());
            if data.is_empty() {
                res = w.write_at(0, Bytes::new()).await;
            }
            while off < data.len() {
                let end = (off + part_size as usize).min(data.len());
                if let Err(e) = w.write_at(off as u64, data.slice(off..end)).await {
                    res = Err(e);
                    break;
                }
                off = end;
            }
            res
        }
        _ => w.write_at(0, data).await,
    };
    match r {
        Ok(()) => w.finish().await,
        Err(e) => {
            let _ = w.abort(false).await;
            Err(e)
        }
    }
}
