//! S3-compatible storage backend for Lumiere Sync (spec §4.3, BE-5, BE-6).
//!
//! Provider differences live in [`ProviderProfile`]; nothing in this crate
//! branches on a provider name. Object-store behaviour follows the spec:
//! folders are implied by keys or zero-byte `name/` markers (VFS-1),
//! modification times travel in rclone-compatible metadata (VFS-3), uploads
//! are multipart with resumable upload IDs (XFER-13), and an ETag is offered
//! as an MD5 only when it really is one (SAFE-3).

mod error;
mod mtime;
mod profile;
mod writer;

pub use profile::{ProviderProfile, S3Provider};

use async_trait::async_trait;
use aws_sdk_s3::Client;
use aws_sdk_s3::config::{
    BehaviorVersion, Credentials, Region, RequestChecksumCalculation, ResponseChecksumValidation, retry::RetryConfig,
    timeout::TimeoutConfig,
};
use aws_sdk_s3::operation::head_object::HeadObjectOutput;
use aws_sdk_s3::presigning::PresigningConfig;
use aws_sdk_s3::primitives::{ByteStream as SdkByteStream, DateTime};
use aws_sdk_s3::types::{
    BucketVersioningStatus, CompletedMultipartUpload, CompletedPart, Delete, MetadataDirective, ObjectIdentifier,
    ObjectLockLegalHoldStatus, ServerSideEncryption,
};
use base64::Engine as _;
use bytes::Bytes;
use error::{from_code, map_err};
use futures::{StreamExt, TryStreamExt};
use ls_vfs::{
    AbandonedUpload, Backend, ByteStream, Capabilities, Checksum, ChecksumKind, CopyLimits, DeleteItem, Entry,
    EntryStream, Error, ErrorKind, MtimeSupport, NameRules, ParallelWrite, PartLimits, PartWriter, RenameSupport,
    Result, ShareLink, VPath, VersionPin, WriteOptions,
};
use md5::{Digest, Md5};
use mtime::{MTIME_KEY, format_mtime, parse_mtime};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Content type of folder markers, as written by the AWS console and rclone.
const DIR_CONTENT_TYPE: &str = "application/x-directory";
/// Default for [`S3Config::max_connections`] when it is 0.
const DEFAULT_CONNECTIONS: usize = 8;
/// SigV4 presigned URLs cannot outlive seven days.
const MAX_PRESIGN_SECS: u64 = 7 * 24 * 3600;

/// Connection settings. `Debug` never prints the secret key or session token.
#[derive(Clone)]
pub struct S3Config {
    pub provider: S3Provider,
    /// Overrides the profile's endpoint. A missing scheme means `https://`.
    pub endpoint: Option<String>,
    pub region: Option<String>,
    pub access_key: String,
    pub secret_key: String,
    pub session_token: Option<String>,
    /// `None`: the root lists buckets and the first path component is the bucket.
    pub bucket: Option<String>,
    /// Key prefix inside `bucket` that acts as the root. Ignored when `bucket` is `None`.
    pub prefix: String,
    /// Overrides the profile's addressing style.
    pub path_style: Option<bool>,
    /// Connection hint reported to the engine; also bounds this backend's own
    /// fan-out (multipart copy). 0 selects a default.
    pub max_connections: usize,
}

impl fmt::Debug for S3Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("S3Config")
            .field("provider", &self.provider)
            .field("endpoint", &self.endpoint)
            .field("region", &self.region)
            .field("access_key", &self.access_key)
            .field("secret_key", &"<redacted>")
            .field("session_token", &self.session_token.as_ref().map(|_| "<redacted>"))
            .field("bucket", &self.bucket)
            .field("prefix", &self.prefix)
            .field("path_style", &self.path_style)
            .field("max_connections", &self.max_connections)
            .finish()
    }
}

/// A bucket and key. `container` marks the bucket (or configured prefix)
/// itself, which always behaves as a folder.
#[derive(Clone, Debug)]
pub(crate) struct Loc {
    pub(crate) bucket: String,
    pub(crate) key: String,
    pub(crate) container: bool,
}

impl Loc {
    /// Prefix under which this location's children live.
    fn child_prefix(&self) -> String {
        if self.key.is_empty() { String::new() } else { format!("{}/", self.key) }
    }
    fn uri(&self) -> String {
        format!("s3://{}/{}", self.bucket, self.key)
    }
}

enum Target {
    /// The bucket list (only without a configured bucket).
    Root,
    Loc(Loc),
}

#[derive(Clone)]
pub(crate) struct Inner {
    pub(crate) client: Client,
    pub(crate) profile: ProviderProfile,
    bucket: Option<String>,
    /// Normalised: no leading or trailing `/`.
    prefix: String,
    host: String,
    access_key: String,
    caps: Capabilities,
    max_conns: usize,
    versioning: bool,
}

/// An S3-compatible bucket, or a whole account when no bucket is configured.
#[derive(Clone)]
pub struct S3Backend(Arc<Inner>);

impl fmt::Debug for S3Backend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The SDK client holds the credentials and is deliberately left out.
        f.debug_struct("S3Backend")
            .field("endpoint", &self.0.host)
            .field("bucket", &self.0.bucket)
            .field("prefix", &self.0.prefix)
            .finish_non_exhaustive()
    }
}

fn build_caps(profile: &ProviderProfile, versioning: bool, max_conns: usize) -> Capabilities {
    let mut c = Capabilities::minimal();
    c.rename = RenameSupport::None;
    c.server_copy = Some(CopyLimits { max_single: profile.max_single_copy, multipart_copy: profile.upload_part_copy });
    c.range_read = true;
    c.parallel_write = ParallelWrite::Multipart(PartLimits {
        min_part: profile.min_part,
        max_part: profile.max_part,
        max_parts: profile.max_parts,
        align: profile.part_align,
    });
    c.real_directories = false;
    c.set_mtime = MtimeSupport::Metadata;
    c.checksums = if profile.etag_is_md5 { vec![ChecksumKind::Md5] } else { vec![] };
    c.versioning = versioning;
    c.max_connections_hint = max_conns;
    c.atomic_put = true;
    c.name_rules = NameRules::Object;
    c.delete_batch = profile.delete_batch;
    c.share_links = true;
    c
}

/// Host (and port) of an endpoint URL, without scheme, credentials or path.
fn endpoint_host(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    authority.rsplit_once('@').map_or(authority, |(_, h)| h).to_ascii_lowercase()
}

impl S3Backend {
    /// Build the client and probe the bucket. Fails early on rejected
    /// credentials, an unreachable endpoint or a missing bucket.
    pub async fn connect(cfg: S3Config) -> Result<Self> {
        let profile = cfg.provider.profile();
        let region = cfg.region.clone().filter(|r| !r.is_empty());
        let endpoint = cfg
            .endpoint
            .clone()
            .filter(|e| !e.trim().is_empty())
            .map(|e| if e.contains("://") { e.trim().to_string() } else { format!("https://{}", e.trim()) })
            .or_else(|| profile.endpoint_for(region.as_deref()));
        let region = region.unwrap_or_else(|| profile.default_region.to_string());
        let host = match &endpoint {
            Some(e) => endpoint_host(e),
            // Only AWS has neither a default endpoint nor a template.
            None if cfg.provider == S3Provider::Aws => format!("s3.{region}.amazonaws.com"),
            None => {
                return Err(Error::new(ErrorKind::Other, format!("{:?} needs an endpoint URL", cfg.provider)));
            }
        };
        if cfg.access_key.is_empty() || cfg.secret_key.is_empty() {
            return Err(Error::new(ErrorKind::Auth, "access key and secret key are required"));
        }
        let bucket = cfg.bucket.clone().map(|b| b.trim_matches('/').to_string()).filter(|b| !b.is_empty());
        let prefix = match &bucket {
            Some(_) => VPath::parse(&cfg.prefix)?.as_str().to_string(),
            None => String::new(),
        };

        // rustls with the ring provider: no C toolchain beyond what ring needs.
        let http = aws_smithy_http_client::Builder::new()
            .tls_provider(aws_smithy_http_client::tls::Provider::Rustls(
                aws_smithy_http_client::tls::rustls_provider::CryptoMode::Ring,
            ))
            .build_https();
        let creds =
            Credentials::new(cfg.access_key.clone(), cfg.secret_key.clone(), cfg.session_token.clone(), None, "static");
        let mut b = aws_sdk_s3::Config::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new(region))
            .credentials_provider(creds)
            .http_client(http)
            .force_path_style(cfg.path_style.unwrap_or(profile.force_path_style))
            // The engine retries with its own policy (XFER-24).
            .retry_config(RetryConfig::disabled())
            .timeout_config(TimeoutConfig::builder().connect_timeout(Duration::from_secs(20)).build())
            // The SDK's default CRC32 trailers are rejected by several
            // S3-compatible servers; parts carry Content-MD5 instead.
            .request_checksum_calculation(RequestChecksumCalculation::WhenRequired)
            .response_checksum_validation(ResponseChecksumValidation::WhenRequired);
        if let Some(e) = &endpoint {
            b = b.endpoint_url(e);
        }
        let client = Client::from_conf(b.build());

        let mut versioning = false;
        if let (Some(bk), true) = (&bucket, profile.supports_versioning) {
            match client.get_bucket_versioning().bucket(bk).send().await {
                Ok(o) => versioning = o.status() == Some(&BucketVersioningStatus::Enabled),
                Err(e) => {
                    let e = map_err(format_args!("GetBucketVersioning s3://{bk}"), e);
                    match e.kind {
                        ErrorKind::Auth | ErrorKind::Transient | ErrorKind::Throttled => return Err(e),
                        ErrorKind::NotFound if e.message.contains("NoSuchBucket") => return Err(e),
                        // Providers that reject the call simply report no versioning.
                        _ => {}
                    }
                }
            }
        }
        let max_conns = if cfg.max_connections == 0 { DEFAULT_CONNECTIONS } else { cfg.max_connections };
        Ok(Self(Arc::new(Inner {
            client,
            profile,
            bucket,
            prefix,
            host,
            access_key: cfg.access_key,
            caps: build_caps(&profile, versioning, max_conns),
            max_conns,
            versioning,
        })))
    }

    fn rebuild(&self, f: impl FnOnce(&mut Inner)) -> Self {
        let mut i = (*self.0).clone();
        f(&mut i);
        i.caps = build_caps(&i.profile, i.versioning, i.max_conns);
        Self(Arc::new(i))
    }

    /// The profile in effect.
    pub fn profile(&self) -> &ProviderProfile {
        &self.0.profile
    }

    fn listing(&self, p: &VPath, recursive: bool, with_times: bool) -> EntryStream {
        let inner = self.0.clone();
        let p = p.clone();
        match inner.target(&p) {
            Target::Loc(loc) => list_loc(inner, p, loc, recursive, with_times),
            Target::Root => async_stream::try_stream! {
                let buckets = inner.list_buckets().await?;
                let mut dirs = Vec::new();
                for b in &buckets {
                    if let Ok(path) = VPath::parse(b) {
                        dirs.push((b.clone(), path));
                    }
                }
                yield dirs.iter().map(|(_, path)| Entry::dir(path.clone())).collect::<Vec<_>>();
                if recursive {
                    for (bucket, path) in dirs {
                        let loc = Loc { bucket, key: String::new(), container: true };
                        let mut s = list_loc(inner.clone(), path, loc, true, with_times);
                        while let Some(batch) = s.next().await {
                            yield batch?;
                        }
                    }
                }
            }
            .boxed(),
        }
    }

    /// Test hook: shrink the multipart limits so tests need not upload 10 MiB.
    #[doc(hidden)]
    pub fn with_part_limits(self, min_part: u64, max_part: u64, max_parts: u32) -> Self {
        self.rebuild(|i| {
            i.profile.min_part = min_part;
            i.profile.max_part = max_part;
            i.profile.max_parts = max_parts;
            i.profile.default_part = min_part;
            i.profile.part_align = 0;
        })
    }

    /// Test hook: change how `server_copy` picks its method.
    #[doc(hidden)]
    pub fn with_copy_limits(self, max_single_copy: Option<u64>, upload_part_copy: bool, copy_part: u64) -> Self {
        self.rebuild(|i| {
            i.profile.max_single_copy = max_single_copy;
            i.profile.upload_part_copy = upload_part_copy;
            i.profile.copy_part = copy_part;
        })
    }

    /// Test hook: toggle `If-None-Match: *` usage.
    #[doc(hidden)]
    pub fn with_conditional_put(self, on: bool) -> Self {
        self.rebuild(|i| i.profile.conditional_put = on)
    }
}

pub(crate) fn md5_b64(data: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(Md5::digest(data))
}

/// Content-MD5 of a part, hashed off the async threads when it is large.
pub(crate) async fn md5_b64_bytes(data: Bytes) -> Result<String> {
    if data.len() < 256 * 1024 {
        return Ok(md5_b64(&data));
    }
    tokio::task::spawn_blocking(move || md5_b64(&data)).await.map_err(|e| Error::other(format!("hashing part: {e}")))
}

fn dt_ms(d: Option<&DateTime>) -> Option<i64> {
    d.and_then(|d| d.to_millis().ok())
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// Lower-case hex MD5 if `etag` has the shape of one (32 hex digits; a
/// multipart ETag has a `-N` suffix and never matches).
fn etag_md5(etag: &str) -> Option<String> {
    let t = etag.trim_matches('"');
    (t.len() == 32 && t.bytes().all(|b| b.is_ascii_hexdigit())).then(|| t.to_ascii_lowercase())
}

/// `x-amz-copy-source` value: URL-encoded `bucket/key` plus optional version.
fn copy_source(loc: &Loc, version_id: Option<&str>) -> String {
    use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
    const KEEP: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.').remove(b'~').remove(b'/');
    let mut s = format!("{}/{}", loc.bucket, utf8_percent_encode(&loc.key, KEEP));
    if let Some(v) = version_id {
        s.push_str("?versionId=");
        s.push_str(&utf8_percent_encode(v, NON_ALPHANUMERIC).to_string());
    }
    s
}

/// User metadata to send for a write: the caller's metadata plus the
/// rclone-compatible mtime (VFS-3).
pub(crate) fn write_metadata(o: &WriteOptions) -> HashMap<String, String> {
    let mut m: HashMap<String, String> = o
        .metadata
        .iter()
        .filter(|(k, _)| !k.eq_ignore_ascii_case(MTIME_KEY))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    if let Some(ms) = o.mtime_ms {
        m.insert(MTIME_KEY.to_string(), format_mtime(ms));
    }
    m
}

/// Everything HeadObject tells us that a copy must carry over (REN-7).
struct Head {
    entry: Entry,
    /// Raw user metadata, including the mtime key.
    metadata: HashMap<String, String>,
    last_modified_ms: Option<i64>,
    cache_control: Option<String>,
    content_disposition: Option<String>,
    content_encoding: Option<String>,
    content_language: Option<String>,
}

impl Inner {
    fn target(&self, p: &VPath) -> Target {
        match &self.bucket {
            Some(b) => {
                let key = match (self.prefix.is_empty(), p.is_root()) {
                    (true, _) => p.as_str().to_string(),
                    (false, true) => self.prefix.clone(),
                    (false, false) => format!("{}/{}", self.prefix, p.as_str()),
                };
                Target::Loc(Loc { bucket: b.clone(), key, container: p.is_root() })
            }
            None if p.is_root() => Target::Root,
            None => {
                let s = p.as_str();
                let (b, key) = s.split_once('/').unwrap_or((s, ""));
                Target::Loc(Loc { bucket: b.to_string(), key: key.to_string(), container: key.is_empty() })
            }
        }
    }

    /// Location of something that must be an object (not the root or a bucket).
    pub(crate) fn object(&self, p: &VPath) -> Result<Loc> {
        match self.target(p) {
            Target::Loc(l) if !l.container => Ok(l),
            _ => Err(Error::new(ErrorKind::InvalidPath, format!("{p} is not an object path"))),
        }
    }

    /// Path of the object `key` in `bucket`, if it lies inside this backend
    /// and is expressible as a [`VPath`].
    fn path_of(&self, bucket: &str, key: &str) -> Option<VPath> {
        let rel = match &self.bucket {
            Some(b) => {
                if b != bucket {
                    return None;
                }
                if self.prefix.is_empty() { key } else { key.strip_prefix(&self.prefix)?.strip_prefix('/')? }
            }
            None => return clean_rel(key).and_then(|k| VPath::parse(bucket).ok()?.join(&k).ok()),
        };
        clean_rel(rel).and_then(|k| VPath::parse(&k).ok())
    }

    fn entry_from_head(&self, path: VPath, h: &HeadObjectOutput) -> Head {
        let raw: HashMap<String, String> = h.metadata().cloned().unwrap_or_default();
        let last_modified_ms = dt_ms(h.last_modified());
        let mut e = Entry::file(path, h.content_length().unwrap_or(0).max(0) as u64);
        e.etag = h.e_tag().map(str::to_string);
        e.version_id = h.version_id().filter(|v| !v.is_empty() && *v != "null").map(str::to_string);
        e.content_type = h.content_type().map(str::to_string);
        let stored = raw.iter().find(|(k, _)| k.eq_ignore_ascii_case(MTIME_KEY)).and_then(|(_, v)| parse_mtime(v));
        e.mtime_ms = stored.or(last_modified_ms);
        e.metadata = raw
            .iter()
            .filter(|(k, _)| !k.eq_ignore_ascii_case(MTIME_KEY))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect::<BTreeMap<_, _>>();
        // SAFE-3: the ETag is an MD5 only for single-part objects that are not
        // encrypted with SSE-KMS or SSE-C, and only where the profile says so.
        let kms = matches!(
            h.server_side_encryption(),
            Some(ServerSideEncryption::AwsKms) | Some(ServerSideEncryption::AwsKmsDsse)
        );
        let sse_c = h.sse_customer_algorithm().is_some();
        if self.profile.etag_is_md5 && !kms && !sse_c {
            e.checksum = e.etag.as_deref().and_then(etag_md5).map(|hex| Checksum { kind: ChecksumKind::Md5, hex });
        }
        Head {
            entry: e,
            metadata: raw,
            last_modified_ms,
            cache_control: h.cache_control().map(str::to_string),
            content_disposition: h.content_disposition().map(str::to_string),
            content_encoding: h.content_encoding().map(str::to_string),
            content_language: h.content_language().map(str::to_string),
        }
    }

    async fn head(&self, path: &VPath, loc: &Loc) -> Result<Head> {
        let h = self
            .client
            .head_object()
            .bucket(&loc.bucket)
            .key(&loc.key)
            .send()
            .await
            .map_err(|e| map_err(format_args!("HeadObject {}", loc.uri()), e))?;
        Ok(self.entry_from_head(path.clone(), &h))
    }

    /// `Ok(None)` when the object does not exist.
    async fn head_opt(&self, path: &VPath, loc: &Loc) -> Result<Option<Head>> {
        match self.head(path, loc).await {
            Ok(h) => Ok(Some(h)),
            Err(e) if e.kind == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub(crate) async fn exists(&self, path: &VPath, loc: &Loc) -> Result<bool> {
        Ok(self.head_opt(path, loc).await?.is_some())
    }

    pub(crate) async fn stat_file(&self, path: &VPath, loc: &Loc) -> Result<Entry> {
        Ok(self.head(path, loc).await?.entry)
    }

    /// Is there a `key/` marker or anything beneath `key/`? (VFS-1)
    async fn is_folder(&self, loc: &Loc) -> Result<bool> {
        let out = self
            .client
            .list_objects_v2()
            .bucket(&loc.bucket)
            .prefix(loc.child_prefix())
            .max_keys(1)
            .send()
            .await
            .map_err(|e| map_err(format_args!("ListObjectsV2 {}", loc.uri()), e))?;
        Ok(!out.contents().is_empty() || !out.common_prefixes().is_empty())
    }

    /// One PutObject; `data` is validated by the server through Content-MD5.
    pub(crate) async fn put_object(
        &self,
        loc: &Loc,
        key: &str,
        data: Bytes,
        content_type: Option<&str>,
        metadata: HashMap<String, String>,
        only_if_absent: bool,
    ) -> Result<(Option<String>, Option<String>)> {
        let md5 = md5_b64_bytes(data.clone()).await?;
        let mut req = self
            .client
            .put_object()
            .bucket(&loc.bucket)
            .key(key)
            .content_length(data.len() as i64)
            .content_md5(md5)
            .set_content_type(content_type.map(str::to_string))
            .set_metadata((!metadata.is_empty()).then_some(metadata))
            .body(SdkByteStream::from(data));
        if only_if_absent && self.profile.conditional_put {
            req = req.if_none_match("*");
        }
        let out = req.send().await.map_err(|e| {
            let e = map_err(format_args!("PutObject s3://{}/{key}", loc.bucket), e);
            if only_if_absent { precondition_means_exists(e) } else { e }
        })?;
        Ok((out.e_tag().map(str::to_string), out.version_id().map(str::to_string)))
    }

    async fn list_buckets(&self) -> Result<Vec<String>> {
        let mut names = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let out = self
                .client
                .list_buckets()
                .set_continuation_token(token.take())
                .send()
                .await
                .map_err(|e| map_err("ListBuckets", e))?;
            names.extend(out.buckets().iter().filter_map(|b| b.name().map(str::to_string)));
            match out.continuation_token() {
                Some(t) if !t.is_empty() => token = Some(t.to_string()),
                _ => return Ok(names),
            }
        }
    }

    async fn object_tagging(&self, loc: &Loc) -> Result<Option<String>> {
        use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
        match self.client.get_object_tagging().bucket(&loc.bucket).key(&loc.key).send().await {
            Ok(o) => {
                let s: Vec<String> = o
                    .tag_set()
                    .iter()
                    .map(|t| {
                        format!(
                            "{}={}",
                            utf8_percent_encode(t.key(), NON_ALPHANUMERIC),
                            utf8_percent_encode(t.value(), NON_ALPHANUMERIC)
                        )
                    })
                    .collect();
                Ok((!s.is_empty()).then(|| s.join("&")))
            }
            Err(e) => {
                let e = map_err(format_args!("GetObjectTagging {}", loc.uri()), e);
                // A server without tagging has no tags to lose.
                if e.kind == ErrorKind::Unsupported { Ok(None) } else { Err(e) }
            }
        }
    }

    /// Copy with `UploadPartCopy` (objects above the single-copy limit).
    async fn multipart_copy(&self, src: &Loc, dst: &Loc, head: &Head, metadata: HashMap<String, String>) -> Result<()> {
        let size = head.entry.size;
        let part = self.profile.copy_part_size_for(size);
        let tagging = self.object_tagging(src).await?;
        let source = copy_source(src, head.entry.version_id.as_deref());
        let created = self
            .client
            .create_multipart_upload()
            .bucket(&dst.bucket)
            .key(&dst.key)
            .set_content_type(head.entry.content_type.clone())
            .set_cache_control(head.cache_control.clone())
            .set_content_disposition(head.content_disposition.clone())
            .set_content_encoding(head.content_encoding.clone())
            .set_content_language(head.content_language.clone())
            .set_metadata((!metadata.is_empty()).then_some(metadata))
            .set_tagging(tagging)
            .send()
            .await
            .map_err(|e| map_err(format_args!("CreateMultipartUpload {}", dst.uri()), e))?;
        let upload_id =
            created.upload_id().ok_or_else(|| Error::other("CreateMultipartUpload returned no upload id"))?;

        let count = size.div_ceil(part);
        let jobs = (0..count).map(|i| {
            let (start, end) = (i * part, ((i + 1) * part).min(size));
            let source = source.clone();
            async move {
                let out = self
                    .client
                    .upload_part_copy()
                    .bucket(&dst.bucket)
                    .key(&dst.key)
                    .upload_id(upload_id)
                    .part_number(i as i32 + 1)
                    .copy_source(source)
                    .copy_source_range(format!("bytes={start}-{}", end - 1))
                    .set_copy_source_if_match(head.entry.etag.clone())
                    .send()
                    .await
                    .map_err(|e| map_err(format_args!("UploadPartCopy {} part {}", dst.uri(), i + 1), e))?;
                let etag = out
                    .copy_part_result()
                    .and_then(|r| r.e_tag())
                    .ok_or_else(|| Error::other("UploadPartCopy returned no ETag"))?;
                Ok::<_, Error>(CompletedPart::builder().part_number(i as i32 + 1).e_tag(etag).build())
            }
        });
        let results: Vec<Result<CompletedPart>> =
            futures::stream::iter(jobs).buffered(self.max_conns.clamp(1, 16)).collect().await;
        let parts: Result<Vec<CompletedPart>> = results.into_iter().collect();
        let done = match parts {
            Ok(parts) => self
                .client
                .complete_multipart_upload()
                .bucket(&dst.bucket)
                .key(&dst.key)
                .upload_id(upload_id)
                .multipart_upload(CompletedMultipartUpload::builder().set_parts(Some(parts)).build())
                .send()
                .await
                .map(|_| ())
                .map_err(|e| map_err(format_args!("CompleteMultipartUpload {}", dst.uri()), e)),
            Err(e) => Err(e),
        };
        if done.is_err() {
            // Best effort: do not leave billable parts behind.
            let _ = self
                .client
                .abort_multipart_upload()
                .bucket(&dst.bucket)
                .key(&dst.key)
                .upload_id(upload_id)
                .send()
                .await;
        }
        done
    }

    /// Delete `keys` (index into the caller's result vector, key) from one bucket.
    async fn delete_keys(&self, bucket: &str, keys: &[(usize, String)], out: &mut [Option<Result<()>>]) {
        for chunk in keys.chunks(self.profile.delete_batch.max(1)) {
            if let [(i, key)] = chunk {
                let r = self.client.delete_object().bucket(bucket).key(key).send().await;
                out[*i] = Some(match r {
                    Ok(_) => Ok(()),
                    Err(e) => match map_err(format_args!("DeleteObject s3://{bucket}/{key}"), e) {
                        // Already gone is the outcome that was asked for.
                        e if e.kind == ErrorKind::NotFound && !e.message.contains("NoSuchBucket") => Ok(()),
                        e => Err(e),
                    },
                });
                continue;
            }
            let res = self.delete_batch(bucket, chunk).await;
            match res {
                Ok(mut failed) => {
                    for (i, key) in chunk {
                        out[*i] = Some(match failed.remove(key.as_str()) {
                            Some(e) => Err(e),
                            None => Ok(()),
                        });
                    }
                }
                Err(e) => {
                    for (i, _) in chunk {
                        out[*i] = Some(Err(e.clone()));
                    }
                }
            }
        }
    }

    /// One DeleteObjects call; returns the keys that failed.
    async fn delete_batch(&self, bucket: &str, chunk: &[(usize, String)]) -> Result<HashMap<String, Error>> {
        let mut ids = Vec::with_capacity(chunk.len());
        for (_, key) in chunk {
            ids.push(
                ObjectIdentifier::builder().key(key).build().map_err(|e| Error::other(format!("delete key: {e}")))?,
            );
        }
        let delete = Delete::builder()
            .set_objects(Some(ids))
            .quiet(true)
            .build()
            .map_err(|e| Error::other(format!("delete request: {e}")))?;
        let out = self
            .client
            .delete_objects()
            .bucket(bucket)
            .delete(delete)
            .customize()
            // Older S3-compatible servers insist on Content-MD5 for this call
            // and do not understand the SDK's x-amz-checksum headers.
            .mutate_request(|req| {
                if let Some(body) = req.body().bytes() {
                    let v = md5_b64(body);
                    req.headers_mut().insert("content-md5", v);
                }
            })
            .send()
            .await
            .map_err(|e| map_err(format_args!("DeleteObjects s3://{bucket} ({} keys)", chunk.len()), e))?;
        let mut failed = HashMap::new();
        for e in out.errors() {
            let Some(key) = e.key() else { continue };
            // S3 reports missing keys as deleted; servers that do not are still fine.
            if e.code() == Some("NoSuchKey") {
                continue;
            }
            failed
                .insert(key.to_string(), from_code(format_args!("delete s3://{bucket}/{key}"), e.code(), e.message()));
        }
        Ok(failed)
    }

    async fn abandoned_in(&self, bucket: &str, prefix: &str, out: &mut Vec<AbandonedUpload>) -> Result<()> {
        let (mut key_marker, mut id_marker): (Option<String>, Option<String>) = (None, None);
        loop {
            let page = self
                .client
                .list_multipart_uploads()
                .bucket(bucket)
                .set_prefix((!prefix.is_empty()).then(|| prefix.to_string()))
                .set_key_marker(key_marker.take())
                .set_upload_id_marker(id_marker.take())
                .send()
                .await
                .map_err(|e| map_err(format_args!("ListMultipartUploads s3://{bucket}"), e))?;
            for u in page.uploads() {
                let (Some(key), Some(id)) = (u.key(), u.upload_id()) else { continue };
                if let Some(path) = self.path_of(bucket, key) {
                    out.push(AbandonedUpload { path, upload_id: id.to_string(), started_ms: dt_ms(u.initiated()) });
                }
            }
            let next_key = page.next_key_marker().filter(|k| !k.is_empty()).map(str::to_string);
            if page.is_truncated() != Some(true) || next_key.is_none() {
                return Ok(());
            }
            key_marker = next_key;
            id_marker = page.next_upload_id_marker().filter(|k| !k.is_empty()).map(str::to_string);
        }
    }
}

/// A failed `If-None-Match: *` means the target exists (REN-6), not that a
/// pinned source changed.
pub(crate) fn precondition_means_exists(mut e: Error) -> Error {
    if e.kind == ErrorKind::Changed {
        e.kind = ErrorKind::AlreadyExists;
        e.message = format!("target already exists ({})", e.message);
    }
    e
}

/// A key (relative to a listing root) that a [`VPath`] can represent exactly:
/// no empty, `.` or `..` components. Returns it without a trailing `/`.
fn clean_rel(rel: &str) -> Option<String> {
    let t = rel.strip_suffix('/').unwrap_or(rel);
    if t.is_empty() || t.contains('\0') || t.split('/').any(|c| c.is_empty() || c == "." || c == "..") {
        return None;
    }
    Some(t.to_string())
}

/// List one bucket location, one batch per ListObjectsV2 page.
/// `with_times`: one HeadObject per file, for the stored modification time.
fn list_loc(inner: Arc<Inner>, base: VPath, loc: Loc, recursive: bool, with_times: bool) -> EntryStream {
    async_stream::try_stream! {
        let prefix = loc.child_prefix();
        let mut seen_dirs: HashSet<String> = HashSet::new();
        let mut found = false;
        let mut token: Option<String> = None;
        loop {
            let page = inner
                .client
                .list_objects_v2()
                .bucket(&loc.bucket)
                .set_prefix((!prefix.is_empty()).then(|| prefix.clone()))
                .set_delimiter((!recursive).then(|| "/".to_string()))
                .set_continuation_token(token.take())
                .send()
                .await
                .map_err(|e| map_err(format_args!("ListObjectsV2 {}", loc.uri()), e))?;
            let mut batch: Vec<Entry> = Vec::new();
            let mut add_dir = |rel: &str, batch: &mut Vec<Entry>| {
                if seen_dirs.insert(rel.to_string())
                    && let Ok(p) = base.join(rel) {
                        batch.push(Entry::dir(p));
                    }
            };
            for cp in page.common_prefixes() {
                found = true;
                let Some(rel) = cp.prefix().and_then(|p| p.strip_prefix(prefix.as_str())).and_then(clean_rel) else {
                    continue;
                };
                add_dir(&rel, &mut batch);
            }
            for o in page.contents() {
                found = true;
                let Some(key) = o.key() else { continue };
                // The folder's own marker proves it exists but is not a child.
                let Some(rel) = key.strip_prefix(prefix.as_str()).filter(|r| !r.is_empty()) else { continue };
                let Some(clean) = clean_rel(rel) else { continue };
                // Folders implied by this key (VFS-1), outermost first.
                let is_marker = rel.ends_with('/');
                let dir_part = if is_marker { Some(clean.as_str()) } else { clean.rsplit_once('/').map(|(d, _)| d) };
                if let Some(d) = dir_part {
                    for (i, _) in d.match_indices('/') {
                        add_dir(&d[..i], &mut batch);
                    }
                    add_dir(d, &mut batch);
                }
                if is_marker {
                    continue;
                }
                let Ok(path) = base.join(&clean) else { continue };
                let mut e = Entry::file(path, o.size().unwrap_or(0).max(0) as u64);
                e.etag = o.e_tag().map(str::to_string);
                e.mtime_ms = dt_ms(o.last_modified());
                batch.push(e);
            }
            if with_times {
                batch = hydrate(&inner, batch).await?;
            }
            let next = page.next_continuation_token().filter(|t| !t.is_empty()).map(str::to_string);
            let more = page.is_truncated() == Some(true) && next.is_some();
            if !batch.is_empty() {
                yield batch;
            }
            if !more {
                break;
            }
            token = next;
        }
        // No objects and no marker: the folder does not exist. Buckets and the
        // configured root always do.
        if !found && !loc.container {
            Err(Error::not_found(&base))?;
        }
    }
    .boxed()
}

/// Replace listed files with what `stat` says about them. One that is gone by
/// now is left out; any other failure ends the listing, because the time of the
/// upload in place of the real one would make the file look changed.
async fn hydrate(inner: &Arc<Inner>, batch: Vec<Entry>) -> Result<Vec<Entry>> {
    futures::stream::iter(batch.into_iter().map(|e| async move {
        if !e.is_file() {
            return Ok(Some(e));
        }
        match inner.stat_file(&e.path, &inner.object(&e.path)?).await {
            Ok(e) => Ok(Some(e)),
            Err(gone) if gone.kind == ErrorKind::NotFound => Ok(None),
            Err(other) => Err(other),
        }
    }))
    .buffered(inner.max_conns.clamp(1, 32))
    .try_filter_map(|e| async move { Ok(e) })
    .try_collect()
    .await
}

#[async_trait]
impl Backend for S3Backend {
    fn capabilities(&self) -> &Capabilities {
        &self.0.caps
    }

    fn endpoint_id(&self) -> String {
        format!("s3:{}:{}", self.0.host, self.0.access_key)
    }

    fn full_path(&self, p: &VPath) -> VPath {
        let Some(bucket) = &self.0.bucket else { return p.clone() };
        VPath::parse(&format!("{bucket}/{}/{}", self.0.prefix, p.as_str())).unwrap_or_else(|_| p.clone())
    }

    fn display_name(&self) -> String {
        match &self.0.bucket {
            Some(b) => format!("s3://{b}"),
            None => self.0.host.clone(),
        }
    }

    async fn stat(&self, p: &VPath) -> Result<Entry> {
        let loc = match self.0.target(p) {
            Target::Root => return Ok(Entry::dir(p.clone())),
            Target::Loc(l) => l,
        };
        if loc.container {
            if self.0.bucket.is_none() {
                self.0
                    .client
                    .head_bucket()
                    .bucket(&loc.bucket)
                    .send()
                    .await
                    .map_err(|e| map_err(format_args!("HeadBucket s3://{}", loc.bucket), e))?;
            }
            return Ok(Entry::dir(p.clone()));
        }
        if let Some(h) = self.0.head_opt(p, &loc).await? {
            return Ok(h.entry);
        }
        if self.0.is_folder(&loc).await? {
            return Ok(Entry::dir(p.clone()));
        }
        Err(Error::not_found(p))
    }

    async fn stat_object(&self, p: &VPath) -> Result<Option<Entry>> {
        match self.0.target(p) {
            // Only an object with this very key is replaced by a new one; keys
            // beneath `key/` are other objects. One HeadObject, no listing.
            Target::Loc(loc) if !loc.container => Ok(self.0.head_opt(p, &loc).await?.map(|h| h.entry)),
            _ => ls_vfs::stat_opt(self, p).await,
        }
    }

    fn list(&self, p: &VPath, recursive: bool) -> EntryStream {
        self.listing(p, recursive, false)
    }

    fn lists_real_times(&self) -> bool {
        false
    }

    fn list_with_times(&self, p: &VPath, recursive: bool) -> EntryStream {
        self.listing(p, recursive, true)
    }

    async fn read_range(&self, p: &VPath, r: Range<u64>, pin: &VersionPin) -> Result<ByteStream> {
        let loc = self.0.object(p)?;
        let mut req = self.0.client.get_object().bucket(&loc.bucket).key(&loc.key);
        // XFER-2: every range comes from the pinned version.
        if let Some(v) = &pin.version_id {
            req = req.version_id(v);
        } else if let Some(etag) = &pin.etag {
            req = req.if_match(etag);
        }
        if r.start >= r.end {
            // A zero-length range cannot be expressed; a HEAD still validates the pin.
            let e = self.0.stat_file(p, &loc).await?;
            if !pin.is_empty() && !pin.matches(&e) {
                return Err(Error::new(ErrorKind::Changed, format!("{p} changed on the server")));
            }
            return Ok(futures::stream::empty().boxed());
        }
        let pinned_version = pin.version_id.is_some();
        let out = req.range(format!("bytes={}-{}", r.start, r.end - 1)).send().await.map_err(|e| {
            let mut e = map_err(format_args!("GetObject {}", loc.uri()), e);
            // The pinned version is gone: the object changed, it is not "missing".
            if pinned_version && e.kind == ErrorKind::NotFound && e.message.contains("NoSuchVersion") {
                e.kind = ErrorKind::Changed;
            }
            e
        })?;
        let mut body = out.body;
        let uri = loc.uri();
        Ok(async_stream::stream! {
            loop {
                match body.next().await {
                    Some(Ok(chunk)) => yield Ok(chunk),
                    Some(Err(e)) => {
                        yield Err(Error::transient(format!("reading {uri}: {e}")));
                        break;
                    }
                    None => break,
                }
            }
        }
        .boxed())
    }

    async fn begin_write(&self, p: &VPath, o: WriteOptions) -> Result<Box<dyn PartWriter>> {
        let loc = self.0.object(p)?;
        writer::begin(self.0.clone(), p.clone(), loc, o).await
    }

    async fn mkdir(&self, p: &VPath) -> Result<()> {
        let loc = match self.0.target(p) {
            Target::Root => return Ok(()),
            Target::Loc(l) => l,
        };
        if loc.container {
            if self.0.bucket.is_some() {
                return Ok(());
            }
            // "New folder" at the account root is a new bucket.
            if self.0.client.head_bucket().bucket(&loc.bucket).send().await.is_ok() {
                return Ok(());
            }
            return match self.0.client.create_bucket().bucket(&loc.bucket).send().await {
                Ok(_) => Ok(()),
                Err(e) => {
                    let e = map_err(format_args!("CreateBucket s3://{}", loc.bucket), e);
                    if e.message.contains("BucketAlreadyOwnedByYou") { Ok(()) } else { Err(e) }
                }
            };
        }
        // VFS-1: a zero-byte `name/` marker. Parents are implied by the key.
        let marker = Loc { bucket: loc.bucket.clone(), key: loc.child_prefix(), container: false };
        let (file, existing) = futures::join!(self.0.exists(p, &loc), self.0.exists(p, &marker));
        if file? {
            return Err(Error::new(ErrorKind::AlreadyExists, format!("a file named {p} is in the way")));
        }
        if existing? {
            return Ok(());
        }
        self.0.put_object(&marker, &marker.key, Bytes::new(), Some(DIR_CONTENT_TYPE), HashMap::new(), false).await?;
        Ok(())
    }

    async fn delete(&self, items: &[DeleteItem]) -> Vec<Result<()>> {
        let mut out: Vec<Option<Result<()>>> = items.iter().map(|_| None).collect();
        let mut by_bucket: BTreeMap<String, Vec<(usize, String)>> = BTreeMap::new();
        for (i, it) in items.iter().enumerate() {
            match self.0.target(&it.path) {
                Target::Loc(l) if !l.container => {
                    // A folder is its marker; implied folders have nothing to remove.
                    let key = if it.is_dir { l.child_prefix() } else { l.key };
                    by_bucket.entry(l.bucket).or_default().push((i, key));
                }
                Target::Loc(l) if it.is_dir && self.0.bucket.is_none() => {
                    // The server refuses unless the bucket is empty.
                    let r = self.0.client.delete_bucket().bucket(&l.bucket).send().await;
                    out[i] =
                        Some(r.map(|_| ()).map_err(|e| map_err(format_args!("DeleteBucket s3://{}", l.bucket), e)));
                }
                _ => {
                    out[i] = Some(Err(Error::new(ErrorKind::InvalidPath, format!("cannot delete {}", it.path))));
                }
            }
        }
        for (bucket, keys) in &by_bucket {
            self.0.delete_keys(bucket, keys, &mut out).await;
        }
        out.into_iter().map(|r| r.unwrap_or_else(|| Err(Error::other("delete produced no result")))).collect()
    }

    async fn server_copy(&self, from: &VPath, to: &VPath, pin: &VersionPin) -> Result<Entry> {
        let src = self.0.object(from)?;
        let dst = self.0.object(to)?;
        let head = self.0.head(from, &src).await?;
        if !pin.is_empty() && !pin.matches(&head.entry) {
            return Err(Error::new(ErrorKind::Changed, format!("{from} changed on the server")));
        }
        // REN-7: an object without stored mtime gets its LastModified recorded,
        // otherwise the copy would appear modified "now".
        let mut metadata = head.metadata.clone();
        let add_mtime = !metadata.keys().any(|k| k.eq_ignore_ascii_case(MTIME_KEY));
        if let (true, Some(ms)) = (add_mtime, head.last_modified_ms) {
            metadata.insert(MTIME_KEY.to_string(), format_mtime(ms));
        }
        let size = head.entry.size;
        // BE-6: the profile decides between CopyObject and UploadPartCopy.
        let single = self.0.profile.max_single_copy.is_none_or(|m| size <= m);
        if single {
            let mut req = self
                .0
                .client
                .copy_object()
                .bucket(&dst.bucket)
                .key(&dst.key)
                .copy_source(copy_source(&src, pin.version_id.as_deref().or(head.entry.version_id.as_deref())))
                // The ETag seen by our HEAD (already checked against the pin)
                // guards against a change between the HEAD and the copy.
                .set_copy_source_if_match(head.entry.etag.clone());
            if add_mtime {
                // REPLACE drops everything not restated here; tags are copied
                // separately by default (TaggingDirective COPY).
                req = req
                    .metadata_directive(MetadataDirective::Replace)
                    .set_metadata(Some(metadata))
                    .set_content_type(head.entry.content_type.clone())
                    .set_cache_control(head.cache_control.clone())
                    .set_content_disposition(head.content_disposition.clone())
                    .set_content_encoding(head.content_encoding.clone())
                    .set_content_language(head.content_language.clone());
            }
            req.send().await.map_err(|e| map_err(format_args!("CopyObject {} -> {}", src.uri(), dst.uri()), e))?;
        } else if self.0.profile.upload_part_copy {
            self.0.multipart_copy(&src, &dst, &head, metadata).await?;
        } else {
            return Err(Error::unsupported(format!(
                "server-side copy of {size} bytes (this provider copies at most {} bytes in one request)",
                self.0.profile.max_single_copy.unwrap_or(0)
            )));
        }
        self.0.stat_file(to, &dst).await
    }

    async fn checksum(&self, p: &VPath, kind: ChecksumKind) -> Result<Option<Checksum>> {
        if kind != ChecksumKind::Md5 || !self.0.profile.etag_is_md5 {
            return Ok(None);
        }
        let loc = self.0.object(p)?;
        // `entry_from_head` applies the SAFE-3 rules.
        Ok(self.0.stat_file(p, &loc).await?.checksum)
    }

    /// Rewrites the mtime metadata by copying the object onto itself, as
    /// rclone does. Only possible up to the single-copy limit.
    async fn set_mtime(&self, p: &VPath, mtime_ms: i64) -> Result<()> {
        let loc = self.0.object(p)?;
        let head = self.0.head(p, &loc).await?;
        if self.0.profile.max_single_copy.is_some_and(|m| head.entry.size > m) {
            return Err(Error::unsupported("setting modification time on an object above the single-copy limit"));
        }
        let mut metadata: HashMap<String, String> = head
            .metadata
            .iter()
            .filter(|(k, _)| !k.eq_ignore_ascii_case(MTIME_KEY))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        metadata.insert(MTIME_KEY.to_string(), format_mtime(mtime_ms));
        self.0
            .client
            .copy_object()
            .bucket(&loc.bucket)
            .key(&loc.key)
            .copy_source(copy_source(&loc, None))
            .set_copy_source_if_match(head.entry.etag.clone())
            .metadata_directive(MetadataDirective::Replace)
            .set_metadata(Some(metadata))
            .set_content_type(head.entry.content_type.clone())
            .set_cache_control(head.cache_control.clone())
            .set_content_disposition(head.content_disposition.clone())
            .set_content_encoding(head.content_encoding.clone())
            .set_content_language(head.content_language.clone())
            .send()
            .await
            .map_err(|e| map_err(format_args!("CopyObject (set mtime) {}", loc.uri()), e))?;
        Ok(())
    }

    async fn share_link(&self, p: &VPath, expires_secs: u64) -> Result<ShareLink> {
        let loc = self.0.object(p)?;
        if expires_secs == 0 || expires_secs > MAX_PRESIGN_SECS {
            return Err(Error::unsupported(format!(
                "share links lasting {expires_secs} s (S3 allows 1 s to {MAX_PRESIGN_SECS} s)"
            )));
        }
        let expires_ms = now_ms() + expires_secs as i64 * 1000;
        let cfg = PresigningConfig::expires_in(Duration::from_secs(expires_secs))
            .map_err(|e| Error::other(format!("share link: {e}")))?;
        let req = self
            .0
            .client
            .get_object()
            .bucket(&loc.bucket)
            .key(&loc.key)
            .presigned(cfg)
            .await
            .map_err(|e| map_err(format_args!("presign {}", loc.uri()), e))?;
        Ok(ShareLink { url: req.uri().to_string(), expires_ms })
    }

    async fn delete_blocked(&self, p: &VPath) -> Result<bool> {
        if !self.0.profile.supports_object_lock {
            return Ok(false);
        }
        let loc = self.0.object(p)?;
        // "Not configured" comes back as several different errors depending on
        // the server (InvalidRequest, NoSuchObjectLockConfiguration, 404, 501);
        // a denied lookup cannot prove a lock either. Only a positive answer
        // or a connection-level failure is reported.
        let fatal = |e: &Error| matches!(e.kind, ErrorKind::Auth | ErrorKind::Transient | ErrorKind::Throttled);
        match self.0.client.get_object_legal_hold().bucket(&loc.bucket).key(&loc.key).send().await {
            Ok(o) => {
                if o.legal_hold().and_then(|h| h.status()) == Some(&ObjectLockLegalHoldStatus::On) {
                    return Ok(true);
                }
            }
            Err(e) => {
                let e = map_err(format_args!("GetObjectLegalHold {}", loc.uri()), e);
                if fatal(&e) {
                    return Err(e);
                }
            }
        }
        match self.0.client.get_object_retention().bucket(&loc.bucket).key(&loc.key).send().await {
            Ok(o) => {
                let until = o.retention().and_then(|r| dt_ms(r.retain_until_date()));
                Ok(until.is_some_and(|ms| ms > now_ms()))
            }
            Err(e) => {
                let e = map_err(format_args!("GetObjectRetention {}", loc.uri()), e);
                if fatal(&e) { Err(e) } else { Ok(false) }
            }
        }
    }

    async fn list_abandoned_uploads(&self) -> Result<Vec<AbandonedUpload>> {
        let mut out = Vec::new();
        match &self.0.bucket {
            Some(b) => {
                let prefix = if self.0.prefix.is_empty() { String::new() } else { format!("{}/", self.0.prefix) };
                self.0.abandoned_in(b, &prefix, &mut out).await?;
            }
            None => {
                for b in self.0.list_buckets().await? {
                    self.0.abandoned_in(&b, "", &mut out).await?;
                }
            }
        }
        Ok(out)
    }

    async fn abort_abandoned_upload(&self, u: &AbandonedUpload) -> Result<()> {
        let loc = self.0.object(&u.path)?;
        match self
            .0
            .client
            .abort_multipart_upload()
            .bucket(&loc.bucket)
            .key(&loc.key)
            .upload_id(&u.upload_id)
            .send()
            .await
        {
            Ok(_) => Ok(()),
            Err(e) => match map_err(format_args!("AbortMultipartUpload {}", loc.uri()), e) {
                e if e.kind == ErrorKind::NotFound => Ok(()),
                e => Err(e),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> S3Config {
        S3Config {
            provider: S3Provider::Minio,
            endpoint: Some("http://127.0.0.1:9".into()),
            region: None,
            access_key: "AKIDEXAMPLE".into(),
            secret_key: "very-secret-value".into(),
            session_token: Some("session-token-value".into()),
            bucket: None,
            prefix: String::new(),
            path_style: None,
            max_connections: 4,
        }
    }

    #[test]
    fn debug_hides_secrets() {
        let s = format!("{:?}", cfg());
        assert!(s.contains("AKIDEXAMPLE"));
        assert!(!s.contains("very-secret-value") && !s.contains("session-token-value"), "{s}");
    }

    #[tokio::test]
    async fn identity_and_key_mapping() {
        // No bucket configured, so connect makes no request.
        let b = S3Backend::connect(cfg()).await.unwrap();
        assert_eq!(b.endpoint_id(), "s3:127.0.0.1:9:AKIDEXAMPLE");
        assert_eq!(b.display_name(), "127.0.0.1:9");
        let dbg = format!("{b:?}");
        assert!(!dbg.contains("very-secret-value") && !dbg.contains("session-token-value"), "{dbg}");
        assert!(matches!(b.0.target(&VPath::root()), Target::Root));
        let l = b.0.object(&VPath::parse("bkt/a/b").unwrap()).unwrap();
        assert_eq!((l.bucket.as_str(), l.key.as_str()), ("bkt", "a/b"));
        assert!(b.0.object(&VPath::parse("bkt").unwrap()).is_err());
        assert_eq!(b.0.path_of("bkt", "a/b").unwrap().as_str(), "bkt/a/b");

        let mut c = cfg();
        c.provider = S3Provider::CloudflareR2; // no versioning probe
        c.bucket = Some("data".into());
        c.prefix = "/team/x/".into();
        let b = S3Backend::connect(c).await.unwrap();
        assert_eq!(b.display_name(), "s3://data");
        let l = b.0.object(&VPath::parse("f.txt").unwrap()).unwrap();
        assert_eq!((l.bucket.as_str(), l.key.as_str()), ("data", "team/x/f.txt"));
        assert_eq!(b.0.path_of("data", "team/x/d/f.txt").unwrap().as_str(), "d/f.txt");
        assert!(b.0.path_of("data", "team/xy/f.txt").is_none());
        assert!(b.0.path_of("other", "team/x/f.txt").is_none());
        assert!(b.0.object(&VPath::root()).is_err());
    }

    #[tokio::test]
    async fn endpoint_is_required_where_no_default_exists() {
        let mut c = cfg();
        c.provider = S3Provider::CloudflareR2;
        c.endpoint = None;
        let e = S3Backend::connect(c).await.unwrap_err();
        assert!(e.message.contains("endpoint"), "{e}");
        assert!(!e.message.contains("very-secret-value"));

        let mut c = cfg();
        c.provider = S3Provider::Aws;
        c.endpoint = None;
        c.region = Some("eu-west-1".into());
        assert_eq!(S3Backend::connect(c).await.unwrap().endpoint_id(), "s3:s3.eu-west-1.amazonaws.com:AKIDEXAMPLE");
    }

    #[test]
    fn helpers() {
        assert_eq!(endpoint_host("https://user:pw@Host.example:9000/path?q"), "host.example:9000");
        assert_eq!(endpoint_host("gateway.storjshare.io"), "gateway.storjshare.io");
        assert_eq!(
            etag_md5("\"9E107D9D372BB6826BD81D3542A419D6\"").as_deref(),
            Some("9e107d9d372bb6826bd81d3542a419d6")
        );
        // SAFE-3: a multipart ETag is not an MD5.
        assert_eq!(etag_md5("\"9e107d9d372bb6826bd81d3542a419d6-3\""), None);
        assert_eq!(etag_md5("\"abc\""), None);
        let l = Loc { bucket: "b".into(), key: "dir/a b+ü.bin".into(), container: false };
        assert_eq!(copy_source(&l, Some("v/1")), "b/dir/a%20b%2B%C3%BC.bin?versionId=v%2F1");
        assert_eq!(clean_rel("a/b/").as_deref(), Some("a/b"));
        assert_eq!(clean_rel("a//b"), None);
        assert_eq!(clean_rel("/"), None);
        assert_eq!(clean_rel("a/../b"), None);
    }

    #[test]
    fn capabilities_follow_the_profile() {
        let c = build_caps(&S3Provider::Aws.profile(), true, 8);
        assert_eq!(c.rename, RenameSupport::None);
        assert_eq!(c.server_copy, Some(CopyLimits { max_single: Some(5 << 30), multipart_copy: true }));
        assert!(c.range_read && c.atomic_put && c.share_links && c.versioning && !c.real_directories);
        assert_eq!(c.set_mtime, MtimeSupport::Metadata);
        assert_eq!(c.name_rules, NameRules::Object);
        assert_eq!(c.delete_batch, 1000);
        assert_eq!(c.checksums, vec![ChecksumKind::Md5]);
        let s = build_caps(&S3Provider::StorjGateway.profile(), false, 8);
        assert_eq!(s.server_copy, Some(CopyLimits { max_single: Some(671_000_000_000), multipart_copy: false }));
        assert!(
            matches!(s.parallel_write, ParallelWrite::Multipart(l) if l.align == 64 << 20 && l.min_part == 5 << 20)
        );
        assert!(s.checksums.is_empty());
    }

    #[test]
    fn write_metadata_carries_rclone_mtime() {
        let mut o = WriteOptions { mtime_ms: Some(1_600_000_000_500), ..Default::default() };
        o.metadata.insert("Mtime".into(), "stale".into());
        o.metadata.insert("color".into(), "blue".into());
        let m = write_metadata(&o);
        assert_eq!(m.get("mtime").map(String::as_str), Some("1600000000.5"));
        assert_eq!(m.get("color").map(String::as_str), Some("blue"));
        assert_eq!(m.len(), 2);
    }
}
