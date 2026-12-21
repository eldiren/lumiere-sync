//! Native Storj backend (spec §4.3 BE-7..BE-9, §5.4 XFER-13, §6).
//!
//! Storj's client library is Go. Per risk R1 this crate does not link it;
//! it runs the pure-Go helper `lsync-storj` (see `helpers/storj`) and talks to
//! it over stdin/stdout (`src/client.rs` documents the protocol). The access grant
//! is handed to the helper in the first message on stdin and appears nowhere
//! else: not in arguments, the environment, `Debug` output, logs or errors.
//!
//! # Mapping
//!
//! * Folders are key prefixes (VFS-1). `mkdir` writes a zero-byte `name/`
//!   marker; folders implied by keys and folders with markers look the same.
//! * With [`StorjConfig::bucket`] unset, the root lists buckets and the first
//!   path component selects the bucket.
//! * Modification time is stored in custom metadata under rclone's key
//!   `rclone:mtime` (RFC 3339), so both tools interoperate (VFS-3). Objects
//!   without it report their creation time.
//! * Content type is stored under `content-type`, the key Storj's S3 gateway
//!   uses.
//! * Storj has no ETag. [`ls_vfs::Entry::etag`] is synthesized as
//!   `<creation time in µs, hex>-<size, hex>`: the satellite assigns a new
//!   creation time whenever a key is (re)written, so the tag changes when the
//!   object is replaced. It survives a rename (`MoveObject` keeps the object)
//!   and a metadata update; it is not a content hash.
//! * `native_rename` is one `MoveObject` call: no object data moves. A move
//!   onto an existing key replaces it on the satellite, hence
//!   `rename_overwrites: true` and the explicit target check when
//!   `overwrite == false` (REN-6).
//! * Writes are multipart uploads (XFER-13) with one part per `write_at`.

mod client;

use async_trait::async_trait;
use bytes::Bytes;
use client::{CallError, Client, Event, Spec};
use futures::StreamExt;
use ls_vfs::*;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::Semaphore;

/// Custom-metadata key rclone's Storj backend uses for modification time.
pub const MTIME_KEY: &str = "rclone:mtime";
/// Longest life of a share link: ten years.
const MAX_SHARE_SECS: u64 = 10 * 365 * 24 * 3600;

/// Custom-metadata key Storj's S3 gateway uses for the content type.
pub const CONTENT_TYPE_KEY: &str = "content-type";

const MIB: u64 = 1024 * 1024;
/// Storj stores objects in 64 MiB segments; parts should be multiples of it.
pub const SEGMENT_SIZE: u64 = 64 * MIB;
/// Satellite default `metainfo.min-part-size`; the last part is exempt.
pub const MIN_PART_SIZE: u64 = 5 * MIB;
/// Satellite default `metainfo.max-number-of-parts`.
pub const MAX_PARTS: u32 = 10_000;
/// Client-side ceiling: a part is held in memory as one buffer.
const MAX_PART_SIZE: u64 = 5 * 1024 * MIB;
/// Default for [`StorjConfig::max_concurrent_segments`]. About 110
/// connections are open per uploading segment, so four is roughly 440
/// connections: within reach of home routers and default descriptor limits.
pub const DEFAULT_MAX_CONCURRENT_SEGMENTS: usize = 4;
/// A downloading segment opens about a third of the connections of an
/// uploading one (35 against 110), so three downloads weigh one upload.
const UPLOAD_WEIGHT: u32 = 3;
const DELETE_CONCURRENCY: usize = 8;

/// How to reach Storj.
#[derive(Clone, Default)]
pub struct StorjConfig {
    /// Serialized access grant. Secret.
    pub access_grant: String,
    /// Fixed bucket, or `None` to list buckets at the root.
    pub bucket: Option<String>,
    /// Key prefix inside `bucket` that becomes the root. Needs `bucket`.
    pub prefix: String,
    /// Helper executable; defaults to [`find_helper`].
    pub helper_path: Option<PathBuf>,
    /// Segments in flight at once (BE-9); `0` means
    /// [`DEFAULT_MAX_CONCURRENT_SEGMENTS`]. An uploading part counts as one,
    /// a ranged download as a third.
    pub max_concurrent_segments: usize,
    /// Tests: run the helper with `--fake` (in-memory store, no network).
    #[doc(hidden)]
    pub fake: bool,
    /// Tests: use this as minimum and default part size instead of
    /// 5 MiB / 64 MiB, so multi-part objects stay small.
    #[doc(hidden)]
    pub test_part_size: Option<u64>,
    /// Tests (fake mode): delay before the first byte of every download.
    #[doc(hidden)]
    pub test_read_delay_ms: u64,
}

impl fmt::Debug for StorjConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StorjConfig")
            .field("access_grant", &"[redacted]")
            .field("bucket", &self.bucket)
            .field("prefix", &self.prefix)
            .field("helper_path", &self.helper_path)
            .field("max_concurrent_segments", &self.max_concurrent_segments)
            .field("fake", &self.fake)
            .finish()
    }
}

/// File name of the helper executable on this platform.
pub fn helper_file_name() -> &'static str {
    if cfg!(windows) { "lsync-storj.exe" } else { "lsync-storj" }
}

/// Locate the helper: `LSYNC_STORJ_HELPER`, then next to the current
/// executable, then `helpers/storj/bin` of the source tree this crate was
/// built from (development), then `PATH`.
pub fn find_helper() -> Option<PathBuf> {
    let name = helper_file_name();
    if let Some(p) = std::env::var_os("LSYNC_STORJ_HELPER").filter(|p| !p.is_empty()) {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(p) = exe.parent().map(|d| d.join(name)).filter(|p| p.is_file())
    {
        return Some(p);
    }
    let dev = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../helpers/storj/bin").join(name);
    if dev.is_file() {
        return Some(dev);
    }
    std::env::var_os("PATH").and_then(|paths| std::env::split_paths(&paths).map(|d| d.join(name)).find(|p| p.is_file()))
}

/// Object description as sent by the helper.
#[derive(Debug, Clone, Deserialize)]
struct Obj {
    key: String,
    #[serde(default)]
    prefix: bool,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    created_us: i64,
    #[serde(default)]
    meta: BTreeMap<String, String>,
}

impl Obj {
    fn etag(&self) -> String {
        format!("{:x}-{:x}", self.created_us, self.size)
    }

    fn into_entry(self, path: VPath) -> Entry {
        let mut e = Entry::file(path, self.size);
        e.etag = Some(self.etag());
        e.mtime_ms = self
            .meta
            .get(MTIME_KEY)
            .and_then(|s| parse_rfc3339_ms(s))
            .or((self.created_us > 0).then_some(self.created_us.div_euclid(1000)));
        let mut meta = self.meta;
        meta.remove(MTIME_KEY);
        e.content_type = meta.remove(CONTENT_TYPE_KEY);
        e.metadata = meta;
        e
    }
}

fn object_of(v: &Value) -> Result<Obj> {
    v.get("object")
        .cloned()
        .and_then(|o| serde_json::from_value(o).ok())
        .ok_or_else(|| Error::other("storj helper sent a response without object details"))
}

/// Where a path lives. `bucket: None` is the list of buckets; an empty `key`
/// is the top of a bucket.
#[derive(Debug, Clone)]
struct Loc {
    bucket: Option<String>,
    key: String,
}

struct Core {
    client: Client,
    bucket: Option<String>,
    prefix: VPath,
    caps: Capabilities,
    /// Default part size and the smallest one accepted.
    part_align: u64,
    min_part: u64,
    /// BE-9: weighted cap on simultaneous segment transfers.
    slots: Arc<Semaphore>,
    endpoint: String,
}

/// A connection to Storj through the `lsync-storj` helper.
#[derive(Clone)]
pub struct StorjBackend {
    core: Arc<Core>,
}

impl fmt::Debug for StorjBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StorjBackend").field("endpoint", &self.core.endpoint).finish()
    }
}

fn changed(p: &VPath) -> Error {
    Error::new(ErrorKind::Changed, format!("{p} changed on the server"))
}

fn exists(p: &VPath) -> Error {
    Error::new(ErrorKind::AlreadyExists, format!("{p} already exists"))
}

impl StorjBackend {
    /// Start the helper and hand it the access grant. A malformed grant fails
    /// here with [`ErrorKind::Auth`]; the network is first touched by the
    /// first operation.
    pub async fn connect(cfg: StorjConfig) -> Result<Self> {
        let prefix = VPath::parse(&cfg.prefix)?;
        let bucket = cfg.bucket.clone().filter(|b| !b.is_empty());
        if bucket.is_none() && !prefix.is_root() {
            return Err(Error::new(ErrorKind::InvalidPath, "a Storj prefix needs a bucket"));
        }
        if bucket.as_deref().is_some_and(|b| b.contains('/')) {
            return Err(Error::new(ErrorKind::InvalidPath, "a Storj bucket name may not contain '/'"));
        }
        let path = match cfg.helper_path.clone().or_else(find_helper) {
            Some(p) => p,
            None => {
                return Err(Error::other(format!(
                    "the Storj helper {} was not found; build it with helpers/storj/build.sh or set LSYNC_STORJ_HELPER",
                    helper_file_name()
                )));
            }
        };
        let (part_align, min_part) = match cfg.test_part_size.filter(|n| *n > 0) {
            Some(n) => (n, n),
            None => (SEGMENT_SIZE, MIN_PART_SIZE),
        };
        let segments = match cfg.max_concurrent_segments {
            0 => DEFAULT_MAX_CONCURRENT_SEGMENTS,
            n => n.min(Semaphore::MAX_PERMITS / UPLOAD_WEIGHT as usize),
        };
        let units = segments * UPLOAD_WEIGHT as usize;

        let client = Client::connect(Spec {
            path,
            fake: cfg.fake,
            access: cfg.access_grant.clone(),
            fake_min_part: if cfg.fake { min_part } else { 0 },
            fake_read_delay_ms: cfg.test_read_delay_ms,
        })
        .await?;

        let mut caps = Capabilities::minimal();
        caps.rename = RenameSupport::PerObject;
        // The satellite's FinishMoveObject deletes an existing unversioned
        // object at the destination; in a versioned bucket it adds a version.
        caps.rename_overwrites = true;
        caps.server_copy = Some(CopyLimits { max_single: None, multipart_copy: false });
        caps.range_read = true;
        caps.parallel_write = ParallelWrite::Multipart(PartLimits {
            min_part,
            max_part: MAX_PART_SIZE,
            max_parts: MAX_PARTS,
            align: part_align,
        });
        caps.real_directories = false;
        caps.set_mtime = MtimeSupport::Metadata;
        caps.checksums = vec![];
        // The public uplink API does not expose object versions.
        caps.versioning = false;
        caps.max_connections_hint = units;
        caps.atomic_put = true;
        caps.name_rules = NameRules::Object;
        caps.delete_batch = 1000;
        caps.share_links = true;
        caps.share_gives_key = true;

        // The id must only be equal for backends whose paths mean the same
        // thing, because the engine passes paths of one to the other.
        let mut endpoint = format!("storj:{}:{}", client.hello.satellite, client.hello.access_id);
        if let Some(b) = &bucket {
            endpoint.push('/');
            endpoint.push_str(b);
            if !prefix.is_root() {
                endpoint.push('/');
                endpoint.push_str(prefix.as_str());
            }
        }
        Ok(Self {
            core: Arc::new(Core {
                client,
                bucket,
                prefix,
                caps,
                part_align,
                min_part,
                slots: Arc::new(Semaphore::new(units)),
                endpoint,
            }),
        })
    }

    /// Process id of the running helper.
    #[doc(hidden)]
    pub async fn helper_pid(&self) -> Option<u32> {
        self.core.client.pid().await
    }

    /// Arguments the helper was started with.
    #[doc(hidden)]
    pub fn helper_args(&self) -> Vec<String> {
        self.core.client.args().into_iter().map(str::to_string).collect()
    }

    /// Kill the helper behind the backend's back (crash tests).
    #[doc(hidden)]
    pub async fn kill_helper(&self) {
        self.core.client.kill().await
    }

    /// Counters of the fake store (fake mode only).
    #[doc(hidden)]
    pub async fn fake_counters(&self) -> Result<BTreeMap<String, i64>> {
        let v = self.core.client.call("counters", json!({}), Bytes::new(), true).await?;
        v.get("counters")
            .cloned()
            .and_then(|c| serde_json::from_value(c).ok())
            .ok_or_else(|| Error::other("storj helper sent no counters"))
    }
}

impl Core {
    fn locate(&self, p: &VPath) -> Loc {
        match &self.bucket {
            Some(b) => Loc { bucket: Some(b.clone()), key: self.prefix.join_path(p).as_str().to_string() },
            None => {
                let mut it = p.as_str().splitn(2, '/');
                match it.next().filter(|b| !b.is_empty()) {
                    None => Loc { bucket: None, key: String::new() },
                    Some(b) => Loc { bucket: Some(b.to_string()), key: it.next().unwrap_or("").to_string() },
                }
            }
        }
    }

    /// Bucket and key of a path that must name an object.
    fn object(&self, p: &VPath, what: &str) -> Result<(String, String)> {
        match self.locate(p) {
            Loc { bucket: Some(b), key } if !key.is_empty() => Ok((b, key)),
            _ => Err(Error::new(ErrorKind::InvalidPath, format!("{what}: {p} is not an object path"))),
        }
    }

    async fn call(&self, op: &str, args: Value) -> std::result::Result<Value, CallError> {
        self.client.call(op, args, Bytes::new(), true).await
    }

    async fn stat_object(&self, bucket: &str, key: &str) -> std::result::Result<Obj, CallError> {
        let v = self.call("stat", json!({ "bucket": bucket, "key": key })).await?;
        object_of(&v).map_err(|e| CallError::new("other", e.message))
    }

    async fn stat_object_opt(&self, bucket: &str, key: &str) -> Result<Option<Obj>> {
        match self.stat_object(bucket, key).await {
            Ok(o) => Ok(Some(o)),
            Err(e) if e.err.kind == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Up to `limit` raw items directly under `prefix` (which ends in `/`).
    async fn peek(&self, bucket: &str, prefix: &str, limit: usize) -> std::result::Result<Vec<Obj>, CallError> {
        let mut call =
            self.client.stream("list", json!({ "bucket": bucket, "prefix": prefix, "limit": limit })).await?;
        let mut out = Vec::new();
        loop {
            match call.next().await? {
                Event::Data(h, _) => out.extend(items_of(&h)),
                Event::Done(_) => return Ok(out),
                Event::Ack => {}
            }
        }
    }

    async fn stat(&self, p: &VPath) -> Result<Entry> {
        if p.is_root() {
            return Ok(Entry::dir(p.clone()));
        }
        let (bucket, key) = match self.locate(p) {
            Loc { bucket: None, .. } => return Ok(Entry::dir(p.clone())),
            Loc { bucket: Some(b), key } if key.is_empty() => {
                self.call("stat_bucket", json!({ "bucket": b })).await?;
                return Ok(Entry::dir(p.clone()));
            }
            Loc { bucket: Some(b), key } => (b, key),
        };
        if let Some(o) = self.stat_object_opt(&bucket, &key).await? {
            return Ok(o.into_entry(p.clone()));
        }
        // No such object: it is a folder if anything lives under `key/`.
        match self.peek(&bucket, &format!("{key}/"), 1).await {
            Ok(items) if !items.is_empty() => Ok(Entry::dir(p.clone())),
            Ok(_) => Err(Error::not_found(p)),
            Err(e) if e.err.kind == ErrorKind::NotFound => Err(Error::not_found(p)),
            Err(e) => Err(e.into()),
        }
    }

    /// Write a small object, creating the bucket when it is missing.
    async fn put(&self, bucket: &str, key: &str, meta: &BTreeMap<String, String>, make_bucket: bool) -> Result<Obj> {
        let args = json!({ "bucket": bucket, "key": key, "meta": meta });
        let v = match self.client.call("put", args.clone(), Bytes::new(), true).await {
            Err(e) if make_bucket && e.is("bucket_not_found") => {
                self.call("ensure_bucket", json!({ "bucket": bucket })).await?;
                self.client.call("put", args, Bytes::new(), true).await?
            }
            r => r?,
        };
        object_of(&v)
    }

    async fn delete_one(&self, item: &DeleteItem) -> Result<()> {
        let loc = self.locate(&item.path);
        let Some(bucket) = loc.bucket else {
            return Err(Error::new(ErrorKind::InvalidPath, "the root cannot be deleted"));
        };
        if !item.is_dir {
            if loc.key.is_empty() {
                return Err(Error::new(ErrorKind::InvalidPath, format!("{} is a bucket, not a file", item.path)));
            }
            // uplink reports a missing key as success, like S3.
            self.call("delete", json!({ "bucket": bucket, "key": loc.key })).await?;
            return Ok(());
        }
        let not_empty = || Error::other(format!("folder not empty: {}", item.path));
        if loc.key.is_empty() {
            if self.bucket.is_some() {
                return Err(Error::new(ErrorKind::InvalidPath, "the root cannot be deleted"));
            }
            return match self.call("delete_bucket", json!({ "bucket": bucket })).await {
                Ok(_) => Ok(()),
                Err(e) if e.is("not_empty") => Err(not_empty()),
                Err(e) => Err(e.into()),
            };
        }
        // A folder is empty when nothing but its own marker is under it.
        let marker = format!("{}/", loc.key);
        match self.peek(&bucket, &marker, 2).await {
            Ok(items) if items.iter().any(|o| o.key != marker) => return Err(not_empty()),
            Ok(_) => {}
            Err(e) if e.err.kind == ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        }
        self.call("delete", json!({ "bucket": bucket, "key": marker })).await?;
        Ok(())
    }

    /// Move or copy, creating the destination bucket if it is missing (as
    /// rclone's Storj backend does).
    async fn transfer_object(&self, op: &str, from: (&str, &str), to: (&str, &str)) -> Result<Value> {
        let args = json!({ "bucket": from.0, "key": from.1, "to_bucket": to.0, "to_key": to.1 });
        // Not replayed automatically: a move that already happened would
        // then look like a missing source.
        let idempotent = op == "copy";
        match self.client.call(op, args.clone(), Bytes::new(), idempotent).await {
            Err(e) if e.is("bucket_not_found") && self.bucket.is_none() => {
                self.call("ensure_bucket", json!({ "bucket": to.0 })).await?;
                Ok(self.client.call(op, args, Bytes::new(), idempotent).await?)
            }
            r => Ok(r?),
        }
    }

    async fn buckets_to_scan(&self) -> Result<Vec<String>> {
        if let Some(b) = &self.bucket {
            return Ok(vec![b.clone()]);
        }
        let v = self.call("list_buckets", json!({})).await?;
        Ok(bucket_names(&v))
    }
}

fn items_of(h: &Value) -> Vec<Obj> {
    h.get("items").cloned().and_then(|i| serde_json::from_value(i).ok()).unwrap_or_default()
}

fn bucket_names(v: &Value) -> Vec<String> {
    v.get("buckets")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|b| b.get("name").and_then(Value::as_str)).map(str::to_string).collect())
        .unwrap_or_default()
}

/// Turns raw listing items into entries: maps markers and collapsed prefixes
/// to folders, synthesizes intermediate folders, drops duplicates and names
/// that cannot be represented safely (SEC-4).
struct ListMapper {
    base: VPath,
    prefix: String,
    recursive: bool,
    dirs: HashSet<String>,
    /// Anything at all was listed, including the folder's own marker.
    seen: bool,
}

impl ListMapper {
    fn new(base: VPath, prefix: String, recursive: bool) -> Self {
        Self { base, prefix, recursive, dirs: HashSet::new(), seen: false }
    }

    fn dir(&mut self, rel: &str, out: &mut Vec<Entry>) {
        if self.dirs.insert(rel.to_string())
            && let Ok(p) = self.base.join(rel)
        {
            out.push(Entry::dir(p));
        }
    }

    fn map(&mut self, items: Vec<Obj>) -> Vec<Entry> {
        let mut out = Vec::with_capacity(items.len());
        for o in items {
            let Some(rel) = o.key.strip_prefix(self.prefix.as_str()).map(str::to_string) else {
                continue;
            };
            self.seen = true;
            if rel.is_empty() {
                continue; // the listed folder's own marker
            }
            let is_dir = o.prefix || rel.ends_with('/');
            let rel = rel.strip_suffix('/').unwrap_or(&rel);
            if rel.split('/').any(|c| check_untrusted_name(c).is_err()) {
                tracing::debug!(target: "lsync_storj", "skipping a key that is not a valid path");
                continue;
            }
            if !self.recursive && rel.contains('/') {
                continue;
            }
            // Folders implied by this key (recursive listings only).
            let mut end = 0;
            while let Some(i) = rel[end..].find('/') {
                end += i;
                self.dir(&rel[..end], &mut out);
                end += 1;
            }
            if is_dir {
                self.dir(rel, &mut out);
            } else if let Ok(p) = self.base.join(rel) {
                out.push(o.into_entry(p));
            }
        }
        out
    }
}

#[async_trait]
impl Backend for StorjBackend {
    fn capabilities(&self) -> &Capabilities {
        &self.core.caps
    }

    /// `storj:<satellite>:<access id>[/<bucket>[/<prefix>]]`. The access id is
    /// a truncated salted hash of the grant, computed by the helper.
    fn endpoint_id(&self) -> String {
        self.core.endpoint.clone()
    }

    fn full_path(&self, p: &VPath) -> VPath {
        let Some(bucket) = &self.core.bucket else { return p.clone() };
        VPath::parse(&format!("{bucket}/{}/{}", self.core.prefix.as_str(), p.as_str())).unwrap_or_else(|_| p.clone())
    }

    fn display_name(&self) -> String {
        match &self.core.bucket {
            Some(b) if self.core.prefix.is_root() => format!("storj://{b}"),
            Some(b) => format!("storj://{b}/{}", self.core.prefix.as_str()),
            None => "storj://".to_string(),
        }
    }

    async fn stat(&self, p: &VPath) -> Result<Entry> {
        self.core.stat(p).await
    }

    fn list(&self, p: &VPath, recursive: bool) -> EntryStream {
        let core = self.core.clone();
        let p = p.clone();
        async_stream::try_stream! {
            let loc = core.locate(&p);
            // (bucket, key prefix, path the keys are relative to)
            let mut targets: Vec<(String, String, VPath)> = Vec::new();
            let single = match loc.bucket {
                Some(b) => {
                    let prefix = if loc.key.is_empty() { String::new() } else { format!("{}/", loc.key) };
                    targets.push((b, prefix, p.clone()));
                    true
                }
                None => {
                    let v = core.call("list_buckets", json!({})).await?;
                    let names: Vec<String> =
                        bucket_names(&v).into_iter().filter(|n| check_untrusted_name(n).is_ok()).collect();
                    let dirs: Vec<Entry> =
                        names.iter().filter_map(|n| VPath::parse(n).ok()).map(Entry::dir).collect();
                    for chunk in dirs.chunks(500) {
                        yield chunk.to_vec();
                    }
                    if recursive {
                        for n in names {
                            if let Ok(base) = VPath::parse(&n) {
                                targets.push((n, String::new(), base));
                            }
                        }
                    }
                    false
                }
            };
            for (bucket, prefix, base) in targets {
                let mut mapper = ListMapper::new(base, prefix.clone(), recursive);
                let args = json!({ "bucket": bucket, "prefix": prefix, "recursive": recursive });
                let mut call = core.client.stream("list", args).await.map_err(Error::from)?;
                loop {
                    match call.next().await.map_err(Error::from)? {
                        Event::Data(h, _) => {
                            let batch = mapper.map(items_of(&h));
                            if !batch.is_empty() {
                                yield batch;
                            }
                        }
                        Event::Done(_) => break,
                        Event::Ack => {}
                    }
                }
                if single && !mapper.seen && !p.is_root() {
                    if prefix.is_empty() {
                        // An empty bucket lists as empty; a missing one must fail.
                        core.call("stat_bucket", json!({ "bucket": bucket })).await?;
                    } else {
                        // No objects and no marker: there is no such folder.
                        Err(Error::not_found(&p))?;
                    }
                }
            }
        }
        .boxed()
    }

    async fn read_range(&self, p: &VPath, r: Range<u64>, pin: &VersionPin) -> Result<ByteStream> {
        let (bucket, key) = self.core.object(p, "read")?;
        let obj = self.core.stat_object(&bucket, &key).await.map_err(|e| match e.err.kind {
            ErrorKind::NotFound => Error::not_found(p),
            _ => e.into(),
        })?;
        let (created_us, size) = (obj.created_us, obj.size);
        if !pin.is_empty() && !pin.matches(&obj.into_entry(p.clone())) {
            return Err(changed(p));
        }
        let end = r.end.min(size);
        if r.start >= end {
            return Ok(futures::stream::empty().boxed());
        }
        // BE-9: one slot for as long as the stream lives.
        let permit = self.core.slots.clone().acquire_owned().await.map_err(|_| Error::cancelled())?;
        // The helper compares these with the metadata of the download it
        // actually opens, which closes the gap between the stat and the read.
        let args = json!({
            "bucket": bucket, "key": key, "offset": r.start, "length": end - r.start,
            "expect_created_us": created_us, "expect_size": size,
        });
        let call = self.core.client.stream("download", args).await.map_err(|e| match e.err.kind {
            ErrorKind::Changed => changed(p),
            _ => e.into(),
        })?;
        let path = p.clone();
        let want = end - r.start;
        // Dropping the stream drops `call`, which cancels the download in the
        // helper, and releases the slot.
        let s = futures::stream::unfold((Some(call), permit, 0u64), move |(call, permit, got)| {
            let path = path.clone();
            async move {
                let mut call = call?;
                loop {
                    match call.next().await {
                        Ok(Event::Data(_, b)) if b.is_empty() => continue,
                        Ok(Event::Data(_, b)) => {
                            let got = got + b.len() as u64;
                            return Some((Ok(b), (Some(call), permit, got)));
                        }
                        Ok(Event::Ack) => continue,
                        Ok(Event::Done(_)) if got == want => return None,
                        Ok(Event::Done(_)) => {
                            let e = Error::transient(format!("download of {path} ended after {got} of {want} bytes"));
                            return Some((Err(e), (None, permit, got)));
                        }
                        Err(e) => {
                            let e = if e.err.kind == ErrorKind::Changed { changed(&path) } else { e.into() };
                            return Some((Err(e), (None, permit, got)));
                        }
                    }
                }
            }
        });
        Ok(s.boxed())
    }

    async fn begin_write(&self, p: &VPath, o: WriteOptions) -> Result<Box<dyn PartWriter>> {
        let core = &self.core;
        let (bucket, key) = core.object(p, "write")?;
        if !o.overwrite && core.stat_object_opt(&bucket, &key).await?.is_some() {
            return Err(exists(p));
        }
        let mut part_size = plan_part_size(o.size, o.part_size, core.part_align, core.min_part);
        let mut upload_id = None;
        let mut held = BTreeMap::new();

        // Resume (XFER-13): reuse the upload if it still exists and the parts
        // it holds fit the file we are about to send.
        if let Some(st) = o.resume.as_ref().and_then(|v| serde_json::from_value::<ResumeState>(v.clone()).ok())
            && st.v == RESUME_VERSION
            && st.bucket == bucket
            && st.key == key
            && st.part_size > 0
        {
            let args = json!({ "bucket": bucket, "key": key, "upload_id": st.upload_id });
            match core.call("list_parts", args.clone()).await {
                Ok(v) => {
                    let parts: Vec<PartInfo> =
                        v.get("parts").cloned().and_then(|x| serde_json::from_value(x).ok()).unwrap_or_default();
                    if parts.iter().all(|x| part_fits(x, st.part_size, o.size)) {
                        part_size = st.part_size;
                        held = parts.into_iter().map(|x| (x.part - 1, x.size)).collect();
                        upload_id = Some(st.upload_id);
                    } else {
                        // The source changed size since: these parts are useless.
                        abort_quietly(core, args).await?;
                    }
                }
                Err(e) if e.is("upload_gone") || e.err.kind == ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        // A zero-byte object needs no multipart upload at all.
        if upload_id.is_none() && o.size != Some(0) {
            let v =
                core.client.call("begin_upload", json!({ "bucket": bucket, "key": key }), Bytes::new(), false).await?;
            let id = v.get("upload_id").and_then(Value::as_str).filter(|s| !s.is_empty());
            upload_id = Some(id.ok_or_else(|| Error::other("storj helper returned no upload id"))?.to_string());
        }
        let completed = held.iter().map(|(i, n)| (*i as u64 * part_size)..(*i as u64 * part_size + n)).collect();
        Ok(Box::new(StorjWriter {
            core: core.clone(),
            path: p.clone(),
            bucket,
            key,
            upload_id,
            part_size,
            opts: o,
            completed,
            parts: Mutex::new(held),
        }))
    }

    async fn mkdir(&self, p: &VPath) -> Result<()> {
        let core = &self.core;
        let loc = core.locate(p);
        let Some(bucket) = loc.bucket else {
            return Ok(());
        };
        if loc.key.is_empty() || p.is_root() {
            core.call("ensure_bucket", json!({ "bucket": bucket })).await?;
            if loc.key.is_empty() {
                return Ok(());
            }
        }
        if !p.is_root() && core.stat_object_opt(&bucket, &loc.key).await?.is_some() {
            return Err(Error::new(ErrorKind::AlreadyExists, format!("a file is in the way: {p}")));
        }
        // VFS-1: a zero-byte `name/` marker.
        core.put(&bucket, &format!("{}/", loc.key), &BTreeMap::new(), true).await?;
        Ok(())
    }

    async fn delete(&self, items: &[DeleteItem]) -> Vec<Result<()>> {
        let core = &self.core;
        let mut out = Vec::with_capacity(items.len());
        for chunk in items.chunks(DELETE_CONCURRENCY) {
            out.extend(futures::future::join_all(chunk.iter().map(|it| core.delete_one(it))).await);
        }
        out
    }

    /// One `MoveObject` call: nothing is downloaded or uploaded. Only objects
    /// can be renamed; the engine renames folders one object at a time.
    async fn native_rename(&self, from: &VPath, to: &VPath, overwrite: bool) -> Result<()> {
        let core = &self.core;
        let (fb, fk) = core.object(from, "rename")?;
        let (tb, tk) = core.object(to, "rename")?;
        if fb == tb && fk == tk {
            return match core.stat_object_opt(&fb, &fk).await? {
                Some(_) => Ok(()),
                None => Err(Error::not_found(from)),
            };
        }
        // REN-6: the satellite would replace the target without asking. The
        // check and the move are separate calls, so a small race remains.
        if !overwrite && core.stat_object_opt(&tb, &tk).await?.is_some() {
            return Err(exists(to));
        }
        core.transfer_object("move", (&fb, &fk), (&tb, &tk)).await.map_err(|e| match e.kind {
            ErrorKind::NotFound => Error::not_found(from),
            _ => e,
        })?;
        Ok(())
    }

    /// `CopyObject`: a server-side copy of any size in one call.
    async fn server_copy(&self, from: &VPath, to: &VPath, pin: &VersionPin) -> Result<Entry> {
        let core = &self.core;
        let (fb, fk) = core.object(from, "copy")?;
        let (tb, tk) = core.object(to, "copy")?;
        let src = match core.stat_object_opt(&fb, &fk).await? {
            Some(o) => o,
            None => return Err(Error::not_found(from)),
        };
        if !pin.is_empty() && !pin.matches(&src.into_entry(from.clone())) {
            return Err(changed(from));
        }
        let v = core.transfer_object("copy", (&fb, &fk), (&tb, &tk)).await?;
        Ok(object_of(&v)?.into_entry(to.clone()))
    }

    /// Rewrites the object's custom metadata (`UpdateObjectMetadata`); the
    /// data and the synthesized etag are untouched.
    async fn set_mtime(&self, p: &VPath, mtime_ms: i64) -> Result<()> {
        let core = &self.core;
        let (bucket, key) = core.object(p, "set modification time")?;
        let mut meta = core.stat_object(&bucket, &key).await?.meta;
        let stamp = format_rfc3339_ms(mtime_ms)
            .ok_or_else(|| Error::other(format!("modification time {mtime_ms} is out of range")))?;
        meta.insert(MTIME_KEY.to_string(), stamp);
        core.call("update_meta", json!({ "bucket": bucket, "key": key, "meta": meta })).await?;
        Ok(())
    }

    /// A link through Storj's link service, which receives a grant limited to
    /// reading this object until the expiry (see `Share` in the helper).
    async fn share_link(&self, p: &VPath, expires_secs: u64) -> Result<ShareLink> {
        let core = &self.core;
        let (bucket, key) = core.object(p, "share")?;
        if expires_secs == 0 || expires_secs > MAX_SHARE_SECS {
            return Err(Error::unsupported(format!(
                "share links lasting {expires_secs} s (Storj links can last 1 s to {MAX_SHARE_SECS} s)"
            )));
        }
        // Registering does not look at the object: a link to nothing would be made.
        if core.stat_object_opt(&bucket, &key).await?.is_none() {
            return Err(Error::not_found(p));
        }
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        let until = now.as_micros() as i64 + expires_secs as i64 * 1_000_000;
        let v = core.call("share", json!({ "bucket": bucket, "key": key, "expires_us": until })).await?;
        match (v["url"].as_str(), v["expires_us"].as_i64()) {
            (Some(url), Some(us)) => Ok(ShareLink { url: url.to_string(), expires_ms: us / 1000 }),
            _ => Err(Error::other("the Storj helper did not return a link")),
        }
    }

    async fn list_abandoned_uploads(&self) -> Result<Vec<AbandonedUpload>> {
        let core = &self.core;
        let mut out = Vec::new();
        for bucket in core.buckets_to_scan().await? {
            let v = core.call("list_uploads", json!({ "bucket": bucket })).await?;
            let ups: Vec<UploadInfo> =
                v.get("uploads").cloned().and_then(|x| serde_json::from_value(x).ok()).unwrap_or_default();
            for u in ups {
                if u.key.split('/').any(|c| check_untrusted_name(c).is_err()) {
                    continue;
                }
                let path = match &core.bucket {
                    Some(_) => VPath::parse(&u.key).ok().and_then(|k| k.strip_prefix(&core.prefix)),
                    None => VPath::parse(&bucket).ok().and_then(|b| b.join(&u.key).ok()),
                };
                if let Some(path) = path.filter(|p| !p.is_root()) {
                    out.push(AbandonedUpload {
                        path,
                        upload_id: u.upload_id,
                        started_ms: (u.created_us > 0).then_some(u.created_us.div_euclid(1000)),
                    });
                }
            }
        }
        Ok(out)
    }

    async fn abort_abandoned_upload(&self, u: &AbandonedUpload) -> Result<()> {
        let (bucket, key) = self.core.object(&u.path, "abort upload")?;
        abort_quietly(&self.core, json!({ "bucket": bucket, "key": key, "upload_id": u.upload_id })).await
    }

    async fn close(&self) {
        self.core.client.shutdown().await;
    }
}

/// Abort an upload; one that is already gone counts as aborted.
async fn abort_quietly(core: &Core, args: Value) -> Result<()> {
    match core.call("abort_upload", args).await {
        Ok(_) => Ok(()),
        Err(e) if e.is("upload_gone") || e.err.kind == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

#[derive(Debug, Deserialize)]
struct PartInfo {
    part: u32,
    size: u64,
}

#[derive(Debug, Deserialize)]
struct UploadInfo {
    key: String,
    upload_id: String,
    #[serde(default)]
    created_us: i64,
}

const RESUME_VERSION: u32 = 1;

/// What `PartWriter::resume_state` persists (XFER-13). Not secret.
#[derive(Debug, serde::Serialize, Deserialize)]
struct ResumeState {
    v: u32,
    bucket: String,
    key: String,
    upload_id: String,
    part_size: u64,
}

/// Can a part found in an old upload be kept for a file of `total` bytes?
/// Part numbers are 1-based on the wire.
fn part_fits(p: &PartInfo, part_size: u64, total: Option<u64>) -> bool {
    if p.part == 0 || p.size == 0 || p.size > part_size {
        return false;
    }
    let start = (p.part as u64 - 1).saturating_mul(part_size);
    match total {
        Some(t) => start < t && p.size == part_size.min(t - start),
        None => true,
    }
}

/// XFER-13: honour the caller's part size, default to one 64 MiB segment, and
/// grow in whole segments when the file would otherwise need more than
/// 10,000 parts.
fn plan_part_size(size: Option<u64>, requested: Option<u64>, align: u64, min_part: u64) -> u64 {
    let mut ps = requested.filter(|n| *n > 0).unwrap_or(align).clamp(min_part.max(1), MAX_PART_SIZE);
    if let Some(size) = size
        && size.div_ceil(ps) > MAX_PARTS as u64
    {
        let need = size.div_ceil(MAX_PARTS as u64);
        ps = need.div_ceil(align).saturating_mul(align).min(MAX_PART_SIZE);
    }
    ps
}

struct StorjWriter {
    core: Arc<Core>,
    path: VPath,
    bucket: String,
    key: String,
    /// `None` only for a declared zero-byte object.
    upload_id: Option<String>,
    part_size: u64,
    opts: WriteOptions,
    /// Ranges the upload already held when it was resumed.
    completed: Vec<Range<u64>>,
    /// Part index → size, for everything the upload holds.
    parts: Mutex<BTreeMap<u32, u64>>,
}

impl StorjWriter {
    fn upload_args(&self, id: &str) -> Value {
        json!({ "bucket": self.bucket, "key": self.key, "upload_id": id })
    }

    fn metadata(&self) -> BTreeMap<String, String> {
        let mut meta = self.opts.metadata.clone();
        if let Some(stamp) = self.opts.mtime_ms.and_then(format_rfc3339_ms) {
            meta.insert(MTIME_KEY.to_string(), stamp);
        }
        if let Some(ct) = self.opts.content_type.clone().filter(|c| !c.is_empty()) {
            meta.insert(CONTENT_TYPE_KEY.to_string(), ct);
        }
        meta
    }

    fn held(&self) -> BTreeMap<u32, u64> {
        self.parts.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Committing a multipart upload with a hole would silently produce a
    /// shorter object, so refuse unless the parts form the whole file.
    fn check_complete(&self, held: &BTreeMap<u32, u64>) -> Result<u64> {
        let mut total = 0u64;
        for (n, (index, size)) in held.iter().enumerate() {
            let last = n + 1 == held.len();
            if *index as usize != n || (!last && *size != self.part_size) {
                return Err(Error::other(format!(
                    "upload of {} is incomplete: part {} is missing or short",
                    self.path,
                    n + 1
                )));
            }
            total += size;
        }
        if let Some(want) = self.opts.size
            && want != total
        {
            return Err(Error::other(format!("upload of {} is incomplete: have {total} of {want} bytes", self.path)));
        }
        Ok(total)
    }
}

#[async_trait]
impl PartWriter for StorjWriter {
    fn layout(&self) -> WriteLayout {
        WriteLayout::Parts { part_size: self.part_size }
    }

    async fn write_at(&self, offset: u64, data: Bytes) -> Result<()> {
        if !offset.is_multiple_of(self.part_size) {
            return Err(Error::other(format!("part offset {offset} is not a multiple of {}", self.part_size)));
        }
        if data.len() as u64 > self.part_size {
            return Err(Error::other(format!("part of {} bytes exceeds the part size {}", data.len(), self.part_size)));
        }
        if data.is_empty() {
            return Ok(()); // how a zero-byte object is "written"
        }
        let index = u32::try_from(offset / self.part_size).ok().filter(|i| *i < MAX_PARTS);
        let Some(index) = index else {
            return Err(Error::other(format!("offset {offset} is beyond the {MAX_PARTS}-part limit")));
        };
        let Some(id) = &self.upload_id else {
            return Err(Error::other("data written to an object declared empty"));
        };
        // BE-9: an uploading segment is the expensive kind.
        let _slot = self.core.slots.acquire_many(UPLOAD_WEIGHT).await.map_err(|_| Error::cancelled())?;
        let mut args = self.upload_args(id);
        args["part"] = json!(index + 1);
        let len = data.len() as u64;
        self.core.client.upload_part(args, data).await?;
        self.parts.lock().unwrap_or_else(|e| e.into_inner()).insert(index, len);
        Ok(())
    }

    /// A part is committed on the satellite before `write_at` returns.
    async fn sync(&self) -> Result<()> {
        Ok(())
    }

    fn resume_state(&self) -> Option<Value> {
        let id = self.upload_id.clone()?;
        serde_json::to_value(ResumeState {
            v: RESUME_VERSION,
            bucket: self.bucket.clone(),
            key: self.key.clone(),
            upload_id: id,
            part_size: self.part_size,
        })
        .ok()
    }

    fn completed(&self) -> Vec<Range<u64>> {
        self.completed.clone()
    }

    async fn finish(self: Box<Self>) -> Result<Entry> {
        let core = &self.core;
        let held = self.held();
        let total = self.check_complete(&held)?;
        if !self.opts.overwrite && core.stat_object_opt(&self.bucket, &self.key).await?.is_some() {
            if let Some(id) = &self.upload_id {
                abort_quietly(core, self.upload_args(id)).await?;
            }
            return Err(exists(&self.path));
        }
        let meta = self.metadata();
        let obj = if held.is_empty() {
            if let Some(id) = &self.upload_id {
                abort_quietly(core, self.upload_args(id)).await?;
            }
            core.put(&self.bucket, &self.key, &meta, false).await?
        } else {
            let id = self.upload_id.as_deref().ok_or_else(|| Error::other("upload has parts but no id"))?;
            let mut args = self.upload_args(id);
            args["meta"] = json!(meta);
            let v = core.client.call("commit_upload", args, Bytes::new(), false).await?;
            object_of(&v)?
        };
        if obj.size != total {
            return Err(Error::other(format!("{} was stored with {} bytes, expected {total}", self.path, obj.size)));
        }
        Ok(obj.into_entry(self.path.clone()))
    }

    async fn abort(self: Box<Self>, keep_partial: bool) -> Result<()> {
        match &self.upload_id {
            Some(id) if !keep_partial => abort_quietly(&self.core, self.upload_args(id)).await,
            _ => Ok(()),
        }
    }
}

// --- RFC 3339 -----------------------------------------------------------

/// Days since 1970-01-01 of a proleptic Gregorian date.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// Milliseconds since the epoch as UTC RFC 3339, which Go's
/// `time.RFC3339Nano` (rclone's format) parses. `None` outside years 0–9999.
fn format_rfc3339_ms(ms: i64) -> Option<String> {
    let secs = ms.div_euclid(1000);
    let millis = ms.rem_euclid(1000);
    let (y, m, d) = civil_from_days(secs.div_euclid(86_400));
    if !(0..=9999).contains(&y) {
        return None;
    }
    let sod = secs.rem_euclid(86_400);
    let mut s = format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}", sod / 3600, sod / 60 % 60, sod % 60);
    if millis != 0 {
        s.push_str(&format!(".{millis:03}"));
    }
    s.push('Z');
    Some(s)
}

/// Parse an RFC 3339 timestamp (any fraction length, `Z` or a numeric
/// offset) to milliseconds since the epoch.
fn parse_rfc3339_ms(s: &str) -> Option<i64> {
    let b = s.trim().as_bytes();
    let num = |r: Range<usize>| -> Option<i64> {
        let t = b.get(r)?;
        if t.is_empty() || !t.iter().all(u8::is_ascii_digit) {
            return None;
        }
        std::str::from_utf8(t).ok()?.parse().ok()
    };
    if b.len() < 20
        || b[4] != b'-'
        || b[7] != b'-'
        || !matches!(b[10], b'T' | b't' | b' ')
        || b[13] != b':'
        || b[16] != b':'
    {
        return None;
    }
    let (y, mo, d, h, mi, sec) = (num(0..4)?, num(5..7)?, num(8..10)?, num(11..13)?, num(14..16)?, num(17..19)?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || sec > 60 {
        return None;
    }
    let mut i = 19;
    let mut millis = 0i64;
    if b[i] == b'.' {
        i += 1;
        let start = i;
        while i < b.len() && b[i].is_ascii_digit() {
            if i - start < 3 {
                millis = millis * 10 + i64::from(b[i] - b'0');
            }
            i += 1;
        }
        if i == start {
            return None;
        }
        for _ in (i - start)..3 {
            millis *= 10;
        }
    }
    let offset_secs = match *b.get(i)? {
        b'Z' | b'z' if i + 1 == b.len() => 0,
        sign @ (b'+' | b'-') if i + 6 == b.len() && b[i + 3] == b':' => {
            let v = num(i + 1..i + 3)? * 3600 + num(i + 4..i + 6)? * 60;
            if sign == b'+' { v } else { -v }
        }
        _ => return None,
    };
    let secs = days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + sec - offset_secs;
    Some(secs * 1000 + millis)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc3339_roundtrip() {
        assert_eq!(format_rfc3339_ms(0).as_deref(), Some("1970-01-01T00:00:00Z"));
        assert_eq!(format_rfc3339_ms(1_600_000_000_000).as_deref(), Some("2020-09-13T12:26:40Z"));
        assert_eq!(format_rfc3339_ms(1_600_000_000_123).as_deref(), Some("2020-09-13T12:26:40.123Z"));
        assert_eq!(format_rfc3339_ms(-1).as_deref(), Some("1969-12-31T23:59:59.999Z"));
        for ms in [0, 1, -1, 951_782_400_000, 1_709_164_800_000, 1_600_000_000_123, 253_402_300_799_999] {
            let s = format_rfc3339_ms(ms).unwrap();
            assert_eq!(parse_rfc3339_ms(&s), Some(ms), "{s}");
        }
        assert_eq!(format_rfc3339_ms(253_402_300_800_000), None);
    }

    #[test]
    fn rfc3339_parses_what_rclone_writes() {
        // Go's time.RFC3339Nano: trailing zeros trimmed, local offsets.
        assert_eq!(parse_rfc3339_ms("2020-09-13T12:26:40.123456789Z"), Some(1_600_000_000_123));
        assert_eq!(parse_rfc3339_ms("2020-09-13T14:26:40.5+02:00"), Some(1_600_000_000_500));
        assert_eq!(parse_rfc3339_ms("2020-09-13T07:56:40-04:30"), Some(1_600_000_000_000));
        for bad in ["", "2020-09-13", "2020-09-13T12:26:40", "2020-13-13T12:26:40Z", "2020-09-13T12:26:40.Z", "x"] {
            assert_eq!(parse_rfc3339_ms(bad), None, "{bad}");
        }
    }

    #[test]
    fn part_sizes() {
        let (align, min) = (SEGMENT_SIZE, MIN_PART_SIZE);
        assert_eq!(plan_part_size(None, None, align, min), SEGMENT_SIZE);
        assert_eq!(plan_part_size(Some(10), None, align, min), SEGMENT_SIZE);
        assert_eq!(plan_part_size(Some(1 << 30), Some(8 * MIB), align, min), 8 * MIB);
        // Below the satellite's minimum: raised.
        assert_eq!(plan_part_size(None, Some(1024), align, min), MIN_PART_SIZE);
        // 1 TiB at 64 MiB would be 16,384 parts: grows to 128 MiB.
        assert_eq!(plan_part_size(Some(1 << 40), None, align, min), 2 * SEGMENT_SIZE);
        let ps = plan_part_size(Some(700 << 30), Some(8 * MIB), align, min);
        assert!(ps.is_multiple_of(SEGMENT_SIZE) && (700u64 << 30).div_ceil(ps) <= MAX_PARTS as u64);
    }

    #[test]
    fn resumed_parts_must_fit() {
        let p = |part, size| PartInfo { part, size };
        assert!(part_fits(&p(1, 100), 100, Some(250)));
        assert!(part_fits(&p(3, 50), 100, Some(250)));
        assert!(!part_fits(&p(3, 100), 100, Some(250)), "last part too long");
        assert!(!part_fits(&p(2, 50), 100, Some(250)), "middle part short");
        assert!(!part_fits(&p(4, 10), 100, Some(250)), "beyond the end");
        assert!(!part_fits(&p(0, 100), 100, None));
        assert!(part_fits(&p(7, 100), 100, None));
    }

    #[test]
    fn listing_maps_markers_and_implied_folders() {
        let o =
            |key: &str, prefix: bool| Obj { key: key.into(), prefix, size: 1, created_us: 5, meta: BTreeMap::new() };
        let base = VPath::parse("x").unwrap();
        let names = |v: Vec<Entry>| -> Vec<(String, bool)> {
            let mut n: Vec<_> = v.into_iter().map(|e| (e.path.as_str().to_string(), e.is_dir())).collect();
            n.sort();
            n
        };
        let mut m = ListMapper::new(base.clone(), "p/".into(), true);
        let got = names(m.map(vec![
            o("p/", false),
            o("p/a/b/c.txt", false),
            o("p/a/", false),
            o("p/d/e/", false),
            o("p//bad", false),
            o("p/../up", false),
        ]));
        let want: Vec<(String, bool)> =
            [("x/a", true), ("x/a/b", true), ("x/a/b/c.txt", false), ("x/d", true), ("x/d/e", true)]
                .into_iter()
                .map(|(a, b)| (a.to_string(), b))
                .collect();
        assert_eq!(got, want);
        assert!(m.seen);

        let mut m = ListMapper::new(base, "p/".into(), false);
        let got = names(m.map(vec![o("p/", false), o("p/f", false), o("p/a/", true), o("p/a/", true)]));
        assert_eq!(got, vec![("x/a".to_string(), true), ("x/f".to_string(), false)]);
    }

    #[test]
    fn debug_output_hides_the_grant() {
        let cfg = StorjConfig { access_grant: "1SECRETGRANTVALUE".into(), ..Default::default() };
        assert!(!format!("{cfg:?}").contains("SECRET"));
    }
}
