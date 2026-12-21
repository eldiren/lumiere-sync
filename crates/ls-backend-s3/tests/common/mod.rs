//! In-process S3 server for tests: an in-memory `s3s::S3` implementation
//! served by hyper on 127.0.0.1. `s3s` does the wire protocol and SigV4
//! verification (header and presigned), so requests are genuinely signed.
//!
//! `s3s-fs` was not used: it has no ListMultipartUploads, tagging, retention
//! or versioning calls, and it maps `name/` markers onto real directories.
#![allow(dead_code)]

use base64::Engine as _;
use bytes::Bytes;
use futures::StreamExt;
use ls_backend_s3::{S3Backend, S3Config, S3Provider};
use md5::{Digest, Md5};
use s3s::dto::*;
use s3s::service::S3ServiceBuilder;
use s3s::{S3, S3Request, S3Response, S3Result, s3_error};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::SystemTime;

pub const ACCESS_KEY: &str = "AKIATESTTESTTESTTEST";
pub const SECRET_KEY: &str = "test-secret-key-0123456789abcdefghij";
/// Minimum part size the server enforces, and the backend's test part size.
pub const MIN_PART: u64 = 64 * 1024;

#[derive(Clone)]
pub struct Obj {
    pub data: Bytes,
    pub etag: String,
    pub modified: SystemTime,
    pub content_type: Option<String>,
    pub metadata: HashMap<String, String>,
    pub tags: Vec<(String, String)>,
}

struct Upload {
    key: String,
    parts: BTreeMap<i32, (Bytes, String)>,
    content_type: Option<String>,
    metadata: HashMap<String, String>,
    tags: Vec<(String, String)>,
    initiated: SystemTime,
}

#[derive(Default)]
pub struct Bucket {
    pub objects: BTreeMap<String, Obj>,
    uploads: BTreeMap<String, Upload>,
    pub versioning: bool,
    pub object_lock: bool,
}

pub struct State {
    pub buckets: BTreeMap<String, Bucket>,
    /// Calls per operation name.
    pub calls: BTreeMap<&'static str, usize>,
    /// Key count of every DeleteObjects request.
    pub delete_batches: Vec<usize>,
    /// UploadPart / PutObject requests that carried a (valid) Content-MD5.
    pub md5_checked: usize,
    /// DeleteObjects requests that carried a Content-MD5 header.
    pub delete_md5: usize,
    /// Honour `If-None-Match: *` (false emulates a provider that ignores it).
    pub conditional_put: bool,
    /// Largest ListObjectsV2 page.
    pub page_size: usize,
    /// CopyObject refuses sources larger than this.
    pub max_copy: u64,
    pub legal_hold: HashSet<(String, String)>,
    pub retained: HashSet<(String, String)>,
    next_id: u64,
}

#[derive(Clone)]
pub struct MemS3(Arc<Mutex<State>>);

fn md5_hex(data: &[u8]) -> String {
    Md5::digest(data).iter().map(|b| format!("{b:02x}")).collect()
}

fn parse_tags(s: &str) -> Vec<(String, String)> {
    s.split('&')
        .filter(|kv| !kv.is_empty())
        .map(|kv| {
            let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
            (k.to_string(), v.to_string())
        })
        .collect()
}

async fn collect(body: Option<StreamingBlob>) -> S3Result<Bytes> {
    let mut out = Vec::new();
    if let Some(mut b) = body {
        while let Some(chunk) = b.next().await {
            out.extend_from_slice(&chunk.map_err(|e| s3_error!(InternalError, "body: {e}"))?);
        }
    }
    Ok(Bytes::from(out))
}

fn check_md5(header: Option<&str>, data: &[u8]) -> S3Result<bool> {
    let Some(h) = header else { return Ok(false) };
    if base64::engine::general_purpose::STANDARD.encode(Md5::digest(data)) != h {
        return Err(s3_error!(BadDigest, "Content-MD5 does not match the body"));
    }
    Ok(true)
}

fn etag_matches(cond: Option<&ETagCondition>, etag: &str) -> bool {
    match cond {
        None => true,
        Some(c) if c.is_any() => true,
        Some(c) => c.as_etag().is_some_and(|e| e.value() == etag),
    }
}

impl MemS3 {
    pub fn new() -> Self {
        Self(Arc::new(Mutex::new(State {
            buckets: BTreeMap::new(),
            calls: BTreeMap::new(),
            delete_batches: vec![],
            md5_checked: 0,
            delete_md5: 0,
            conditional_put: true,
            page_size: 1000,
            max_copy: u64::MAX,
            legal_hold: HashSet::new(),
            retained: HashSet::new(),
            next_id: 0,
        })))
    }
    pub fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap()
    }
    fn call(&self, op: &'static str) -> MutexGuard<'_, State> {
        let mut s = self.state();
        *s.calls.entry(op).or_default() += 1;
        s
    }
    pub fn calls(&self, op: &str) -> usize {
        self.state().calls.get(op).copied().unwrap_or(0)
    }
    pub fn reset_calls(&self) {
        self.state().calls.clear();
    }
    pub fn create_bucket_now(&self, name: &str) {
        self.state().buckets.entry(name.to_string()).or_default();
    }
    /// Store an object directly, bypassing the API.
    pub fn seed(&self, bucket: &str, key: &str, data: impl Into<Bytes>) {
        let data = data.into();
        let obj = Obj {
            etag: md5_hex(&data),
            data,
            modified: SystemTime::now(),
            content_type: None,
            metadata: HashMap::new(),
            tags: vec![],
        };
        self.state().buckets.entry(bucket.to_string()).or_default().objects.insert(key.to_string(), obj);
    }
    pub fn object(&self, bucket: &str, key: &str) -> Option<Obj> {
        self.state().buckets.get(bucket)?.objects.get(key).cloned()
    }
    pub fn keys(&self, bucket: &str) -> Vec<String> {
        self.state().buckets.get(bucket).map(|b| b.objects.keys().cloned().collect()).unwrap_or_default()
    }
    pub fn pending_uploads(&self, bucket: &str) -> usize {
        self.state().buckets.get(bucket).map_or(0, |b| b.uploads.len())
    }
    pub fn update(&self, bucket: &str, key: &str, f: impl FnOnce(&mut Obj)) {
        f(self.state().buckets.get_mut(bucket).unwrap().objects.get_mut(key).unwrap());
    }
}

fn bucket<'a>(s: &'a mut State, name: &str) -> S3Result<&'a mut Bucket> {
    s.buckets.get_mut(name).ok_or_else(|| s3_error!(NoSuchBucket, "no bucket {name}"))
}

fn object<'a>(s: &'a mut State, b: &str, key: &str) -> S3Result<&'a mut Obj> {
    bucket(s, b)?.objects.get_mut(key).ok_or_else(|| s3_error!(NoSuchKey, "no key {key}"))
}

fn source(cs: &CopySource) -> S3Result<(String, String)> {
    match cs {
        CopySource::Bucket { bucket, key, .. } => Ok((bucket.to_string(), key.to_string())),
        _ => Err(s3_error!(NotImplemented)),
    }
}

fn ok<T>(v: T) -> S3Result<S3Response<T>> {
    Ok(S3Response::new(v))
}

#[async_trait::async_trait]
impl S3 for MemS3 {
    async fn list_buckets(&self, _: S3Request<ListBucketsInput>) -> S3Result<S3Response<ListBucketsOutput>> {
        let s = self.call("ListBuckets");
        let buckets =
            s.buckets.keys().map(|n| s3s::dto::Bucket { name: Some(n.clone()), ..Default::default() }).collect();
        ok(ListBucketsOutput { buckets: Some(buckets), ..Default::default() })
    }

    async fn head_bucket(&self, req: S3Request<HeadBucketInput>) -> S3Result<S3Response<HeadBucketOutput>> {
        let mut s = self.call("HeadBucket");
        bucket(&mut s, &req.input.bucket)?;
        ok(HeadBucketOutput::default())
    }

    async fn create_bucket(&self, req: S3Request<CreateBucketInput>) -> S3Result<S3Response<CreateBucketOutput>> {
        let mut s = self.call("CreateBucket");
        if s.buckets.contains_key(&req.input.bucket) {
            return Err(s3_error!(BucketAlreadyOwnedByYou));
        }
        s.buckets.insert(req.input.bucket, Bucket::default());
        ok(CreateBucketOutput::default())
    }

    async fn delete_bucket(&self, req: S3Request<DeleteBucketInput>) -> S3Result<S3Response<DeleteBucketOutput>> {
        let mut s = self.call("DeleteBucket");
        if !bucket(&mut s, &req.input.bucket)?.objects.is_empty() {
            return Err(s3_error!(BucketNotEmpty));
        }
        s.buckets.remove(&req.input.bucket);
        ok(DeleteBucketOutput::default())
    }

    async fn get_bucket_versioning(
        &self,
        req: S3Request<GetBucketVersioningInput>,
    ) -> S3Result<S3Response<GetBucketVersioningOutput>> {
        let mut s = self.call("GetBucketVersioning");
        let on = bucket(&mut s, &req.input.bucket)?.versioning;
        ok(GetBucketVersioningOutput {
            status: on.then(|| BucketVersioningStatus::from_static(BucketVersioningStatus::ENABLED)),
            ..Default::default()
        })
    }

    async fn head_object(&self, req: S3Request<HeadObjectInput>) -> S3Result<S3Response<HeadObjectOutput>> {
        let mut s = self.call("HeadObject");
        let o = object(&mut s, &req.input.bucket, &req.input.key)?;
        ok(HeadObjectOutput {
            content_length: Some(o.data.len() as i64),
            e_tag: Some(ETag::Strong(o.etag.clone())),
            last_modified: Some(o.modified.into()),
            content_type: o.content_type.clone(),
            metadata: Some(o.metadata.clone()),
            ..Default::default()
        })
    }

    async fn get_object(&self, req: S3Request<GetObjectInput>) -> S3Result<S3Response<GetObjectOutput>> {
        let mut s = self.call("GetObject");
        let i = req.input;
        let o = object(&mut s, &i.bucket, &i.key)?;
        if !etag_matches(i.if_match.as_ref(), &o.etag) {
            return Err(s3_error!(PreconditionFailed, "If-Match failed"));
        }
        let len = o.data.len() as u64;
        let (data, content_range) = match &i.range {
            Some(r) => {
                let r = r.check(len)?;
                (o.data.slice(r.start as usize..r.end as usize), Some(format!("bytes {}-{}/{len}", r.start, r.end - 1)))
            }
            None => (o.data.clone(), None),
        };
        ok(GetObjectOutput {
            content_length: Some(data.len() as i64),
            content_range,
            body: Some(StreamingBlob::from_bytes(data)),
            e_tag: Some(ETag::Strong(o.etag.clone())),
            last_modified: Some(o.modified.into()),
            content_type: o.content_type.clone(),
            metadata: Some(o.metadata.clone()),
            ..Default::default()
        })
    }

    async fn put_object(&self, req: S3Request<PutObjectInput>) -> S3Result<S3Response<PutObjectOutput>> {
        let i = req.input;
        let data = collect(i.body).await?;
        let had_md5 = check_md5(i.content_md5.as_deref(), &data)?;
        let mut s = self.call("PutObject");
        s.md5_checked += usize::from(had_md5);
        let honour = s.conditional_put;
        let b = bucket(&mut s, &i.bucket)?;
        if honour && i.if_none_match.as_ref().is_some_and(|c| c.is_any()) && b.objects.contains_key(&i.key) {
            return Err(s3_error!(PreconditionFailed, "object exists"));
        }
        let etag = md5_hex(&data);
        b.objects.insert(
            i.key,
            Obj {
                data,
                etag: etag.clone(),
                modified: SystemTime::now(),
                content_type: i.content_type,
                metadata: i.metadata.unwrap_or_default(),
                tags: i.tagging.as_deref().map(parse_tags).unwrap_or_default(),
            },
        );
        ok(PutObjectOutput { e_tag: Some(ETag::Strong(etag)), ..Default::default() })
    }

    async fn delete_object(&self, req: S3Request<DeleteObjectInput>) -> S3Result<S3Response<DeleteObjectOutput>> {
        let mut s = self.call("DeleteObject");
        let id = (req.input.bucket.clone(), req.input.key.clone());
        if s.legal_hold.contains(&id) || s.retained.contains(&id) {
            return Err(s3_error!(AccessDenied, "Access Denied because object protected by object lock."));
        }
        bucket(&mut s, &req.input.bucket)?.objects.remove(&req.input.key);
        ok(DeleteObjectOutput::default())
    }

    async fn delete_objects(&self, req: S3Request<DeleteObjectsInput>) -> S3Result<S3Response<DeleteObjectsOutput>> {
        let has_md5 = req.headers.contains_key("content-md5");
        let mut s = self.call("DeleteObjects");
        let i = req.input;
        let n = i.delete.objects.len();
        if n > 1000 {
            return Err(s3_error!(MalformedXML, "more than 1000 keys"));
        }
        s.delete_batches.push(n);
        s.delete_md5 += usize::from(has_md5);
        let mut errors = Vec::new();
        for o in i.delete.objects {
            let id = (i.bucket.clone(), o.key.clone());
            if s.legal_hold.contains(&id) || s.retained.contains(&id) {
                errors.push(Error {
                    code: Some("AccessDenied".into()),
                    key: Some(o.key),
                    message: Some("Access Denied because object protected by object lock.".into()),
                    version_id: None,
                });
                continue;
            }
            bucket(&mut s, &i.bucket)?.objects.remove(&o.key);
        }
        ok(DeleteObjectsOutput { errors: Some(errors), ..Default::default() })
    }

    async fn list_objects_v2(&self, req: S3Request<ListObjectsV2Input>) -> S3Result<S3Response<ListObjectsV2Output>> {
        let mut s = self.call("ListObjectsV2");
        let i = req.input;
        let page = s.page_size;
        let b = bucket(&mut s, &i.bucket)?;
        let prefix = i.prefix.clone().unwrap_or_default();
        let delim = i.delimiter.clone().filter(|d| !d.is_empty());
        let max = (i.max_keys.unwrap_or(1000).max(1) as usize).min(page);
        // The token is the last key or common prefix returned.
        let after = i.continuation_token.clone().or(i.start_after.clone()).unwrap_or_default();
        let mut contents = Vec::new();
        let mut prefixes: Vec<String> = Vec::new();
        let mut last = String::new();
        let mut truncated = false;
        for (key, o) in b.objects.range(prefix.clone()..) {
            if !key.starts_with(&prefix) {
                break;
            }
            let rolled = delim
                .as_ref()
                .and_then(|d| key[prefix.len()..].find(d.as_str()).map(|x| &key[..prefix.len() + x + d.len()]));
            // Skip what earlier pages returned, including whole rolled-up prefixes.
            if !after.is_empty() && (key.as_str() <= after.as_str() || rolled.is_some_and(|r| r <= after.as_str())) {
                continue;
            }
            if rolled.is_some_and(|r| prefixes.last().is_some_and(|l| l == r)) {
                continue;
            }
            if contents.len() + prefixes.len() == max {
                truncated = true;
                break;
            }
            match rolled {
                Some(r) => {
                    prefixes.push(r.to_string());
                    last = r.to_string();
                }
                None => {
                    contents.push(Object {
                        key: Some(key.clone()),
                        size: Some(o.data.len() as i64),
                        e_tag: Some(ETag::Strong(o.etag.clone())),
                        last_modified: Some(o.modified.into()),
                        ..Default::default()
                    });
                    last = key.clone();
                }
            }
        }
        ok(ListObjectsV2Output {
            name: Some(i.bucket),
            prefix: i.prefix,
            delimiter: i.delimiter,
            key_count: Some((contents.len() + prefixes.len()) as i32),
            max_keys: Some(max as i32),
            is_truncated: Some(truncated),
            next_continuation_token: truncated.then_some(last),
            contents: Some(contents),
            common_prefixes: Some(prefixes.into_iter().map(|p| CommonPrefix { prefix: Some(p) }).collect()),
            ..Default::default()
        })
    }

    async fn copy_object(&self, req: S3Request<CopyObjectInput>) -> S3Result<S3Response<CopyObjectOutput>> {
        let mut s = self.call("CopyObject");
        let i = req.input;
        let (sb, sk) = source(&i.copy_source)?;
        let max_copy = s.max_copy;
        let mut o = object(&mut s, &sb, &sk)?.clone();
        if !etag_matches(i.copy_source_if_match.as_ref(), &o.etag) {
            return Err(s3_error!(PreconditionFailed, "x-amz-copy-source-if-match failed"));
        }
        if o.data.len() as u64 > max_copy {
            return Err(s3_error!(InvalidRequest, "source is larger than the maximum allowable size for a copy"));
        }
        if i.metadata_directive.as_ref().is_some_and(|d| d.as_str() == MetadataDirective::REPLACE) {
            o.metadata = i.metadata.unwrap_or_default();
            o.content_type = i.content_type;
        }
        if i.tagging_directive.as_ref().is_some_and(|d| d.as_str() == TaggingDirective::REPLACE) {
            o.tags = i.tagging.as_deref().map(parse_tags).unwrap_or_default();
        }
        o.modified = SystemTime::now();
        let result = CopyObjectResult {
            e_tag: Some(ETag::Strong(o.etag.clone())),
            last_modified: Some(o.modified.into()),
            ..Default::default()
        };
        bucket(&mut s, &i.bucket)?.objects.insert(i.key, o);
        ok(CopyObjectOutput { copy_object_result: Some(result), ..Default::default() })
    }

    async fn create_multipart_upload(
        &self,
        req: S3Request<CreateMultipartUploadInput>,
    ) -> S3Result<S3Response<CreateMultipartUploadOutput>> {
        let mut s = self.call("CreateMultipartUpload");
        let i = req.input;
        s.next_id += 1;
        let id = format!("upload-{}", s.next_id);
        bucket(&mut s, &i.bucket)?.uploads.insert(
            id.clone(),
            Upload {
                key: i.key.clone(),
                parts: BTreeMap::new(),
                content_type: i.content_type,
                metadata: i.metadata.unwrap_or_default(),
                tags: i.tagging.as_deref().map(parse_tags).unwrap_or_default(),
                initiated: SystemTime::now(),
            },
        );
        ok(CreateMultipartUploadOutput {
            bucket: Some(i.bucket),
            key: Some(i.key),
            upload_id: Some(id),
            ..Default::default()
        })
    }

    async fn upload_part(&self, req: S3Request<UploadPartInput>) -> S3Result<S3Response<UploadPartOutput>> {
        let i = req.input;
        let data = collect(i.body).await?;
        let had_md5 = check_md5(i.content_md5.as_deref(), &data)?;
        let mut s = self.call("UploadPart");
        s.md5_checked += usize::from(had_md5);
        let up = bucket(&mut s, &i.bucket)?.uploads.get_mut(&i.upload_id).ok_or_else(|| s3_error!(NoSuchUpload))?;
        let etag = md5_hex(&data);
        up.parts.insert(i.part_number, (data, etag.clone()));
        ok(UploadPartOutput { e_tag: Some(ETag::Strong(etag)), ..Default::default() })
    }

    async fn upload_part_copy(
        &self,
        req: S3Request<UploadPartCopyInput>,
    ) -> S3Result<S3Response<UploadPartCopyOutput>> {
        let mut s = self.call("UploadPartCopy");
        let i = req.input;
        let (sb, sk) = source(&i.copy_source)?;
        let o = object(&mut s, &sb, &sk)?.clone();
        if !etag_matches(i.copy_source_if_match.as_ref(), &o.etag) {
            return Err(s3_error!(PreconditionFailed, "x-amz-copy-source-if-match failed"));
        }
        let data = match i.copy_source_range.as_deref() {
            Some(r) => {
                let (a, z) = r
                    .strip_prefix("bytes=")
                    .and_then(|r| r.split_once('-'))
                    .and_then(|(a, z)| Some((a.parse::<usize>().ok()?, z.parse::<usize>().ok()?)))
                    .filter(|(a, z)| a <= z && *z < o.data.len())
                    .ok_or_else(|| s3_error!(InvalidArgument, "bad x-amz-copy-source-range {r}"))?;
                o.data.slice(a..=z)
            }
            None => o.data.clone(),
        };
        let up = bucket(&mut s, &i.bucket)?.uploads.get_mut(&i.upload_id).ok_or_else(|| s3_error!(NoSuchUpload))?;
        let etag = md5_hex(&data);
        up.parts.insert(i.part_number, (data, etag.clone()));
        ok(UploadPartCopyOutput {
            copy_part_result: Some(CopyPartResult { e_tag: Some(ETag::Strong(etag)), ..Default::default() }),
            ..Default::default()
        })
    }

    async fn list_parts(&self, req: S3Request<ListPartsInput>) -> S3Result<S3Response<ListPartsOutput>> {
        let mut s = self.call("ListParts");
        let i = req.input;
        let up = bucket(&mut s, &i.bucket)?.uploads.get(&i.upload_id).ok_or_else(|| s3_error!(NoSuchUpload))?;
        // Two parts per page so pagination is exercised.
        let after = i.part_number_marker.unwrap_or(0);
        let mut it = up.parts.iter().filter(|(n, _)| **n > after);
        let parts: Vec<Part> = it
            .by_ref()
            .take(2)
            .map(|(n, (d, e))| Part {
                part_number: Some(*n),
                size: Some(d.len() as i64),
                e_tag: Some(ETag::Strong(e.clone())),
                ..Default::default()
            })
            .collect();
        let truncated = it.next().is_some();
        ok(ListPartsOutput {
            bucket: Some(i.bucket),
            key: Some(i.key),
            upload_id: Some(i.upload_id),
            is_truncated: Some(truncated),
            next_part_number_marker: parts.last().and_then(|p| p.part_number),
            parts: Some(parts),
            ..Default::default()
        })
    }

    async fn complete_multipart_upload(
        &self,
        req: S3Request<CompleteMultipartUploadInput>,
    ) -> S3Result<S3Response<CompleteMultipartUploadOutput>> {
        let mut s = self.call("CompleteMultipartUpload");
        let i = req.input;
        let honour = s.conditional_put;
        let b = bucket(&mut s, &i.bucket)?;
        let up = b.uploads.get(&i.upload_id).ok_or_else(|| s3_error!(NoSuchUpload))?;
        let listed = i.multipart_upload.and_then(|m| m.parts).unwrap_or_default();
        if listed.is_empty() {
            return Err(s3_error!(MalformedXML, "no parts"));
        }
        let mut data = Vec::new();
        let mut md5s = Vec::new();
        for (idx, p) in listed.iter().enumerate() {
            let n = p.part_number.unwrap_or(0);
            if n != idx as i32 + 1 {
                return Err(s3_error!(InvalidPartOrder));
            }
            let (bytes, etag) = up.parts.get(&n).ok_or_else(|| s3_error!(InvalidPart, "part {n} missing"))?;
            if p.e_tag.as_ref().map(|e| e.value()) != Some(etag.as_str()) {
                return Err(s3_error!(InvalidPart, "part {n} ETag mismatch"));
            }
            if idx + 1 < listed.len() && (bytes.len() as u64) < MIN_PART {
                return Err(s3_error!(EntityTooSmall, "part {n} is smaller than the minimum"));
            }
            data.extend_from_slice(bytes);
            md5s.extend_from_slice(&Md5::digest(bytes));
        }
        if honour && i.if_none_match.as_ref().is_some_and(|c| c.is_any()) && b.objects.contains_key(&i.key) {
            return Err(s3_error!(PreconditionFailed, "object exists"));
        }
        let up = b.uploads.remove(&i.upload_id).ok_or_else(|| s3_error!(NoSuchUpload))?;
        // Like S3: MD5 of the part MD5s plus the part count. Not an MD5 of the content.
        let etag = format!("{}-{}", md5_hex(&md5s), listed.len());
        b.objects.insert(
            i.key.clone(),
            Obj {
                data: Bytes::from(data),
                etag: etag.clone(),
                modified: SystemTime::now(),
                content_type: up.content_type,
                metadata: up.metadata,
                tags: up.tags,
            },
        );
        ok(CompleteMultipartUploadOutput {
            bucket: Some(i.bucket),
            key: Some(i.key),
            e_tag: Some(ETag::Strong(etag)),
            ..Default::default()
        })
    }

    async fn abort_multipart_upload(
        &self,
        req: S3Request<AbortMultipartUploadInput>,
    ) -> S3Result<S3Response<AbortMultipartUploadOutput>> {
        let mut s = self.call("AbortMultipartUpload");
        bucket(&mut s, &req.input.bucket)?
            .uploads
            .remove(&req.input.upload_id)
            .ok_or_else(|| s3_error!(NoSuchUpload))?;
        ok(AbortMultipartUploadOutput::default())
    }

    async fn list_multipart_uploads(
        &self,
        req: S3Request<ListMultipartUploadsInput>,
    ) -> S3Result<S3Response<ListMultipartUploadsOutput>> {
        let mut s = self.call("ListMultipartUploads");
        let i = req.input;
        let prefix = i.prefix.clone().unwrap_or_default();
        let uploads = bucket(&mut s, &i.bucket)?
            .uploads
            .iter()
            .filter(|(_, u)| u.key.starts_with(&prefix))
            .map(|(id, u)| MultipartUpload {
                key: Some(u.key.clone()),
                upload_id: Some(id.clone()),
                initiated: Some(u.initiated.into()),
                ..Default::default()
            })
            .collect();
        ok(ListMultipartUploadsOutput {
            bucket: Some(i.bucket),
            is_truncated: Some(false),
            uploads: Some(uploads),
            ..Default::default()
        })
    }

    async fn get_object_tagging(
        &self,
        req: S3Request<GetObjectTaggingInput>,
    ) -> S3Result<S3Response<GetObjectTaggingOutput>> {
        let mut s = self.call("GetObjectTagging");
        let o = object(&mut s, &req.input.bucket, &req.input.key)?;
        let tag_set = o.tags.iter().map(|(k, v)| Tag { key: Some(k.clone()), value: Some(v.clone()) }).collect();
        ok(GetObjectTaggingOutput { tag_set, ..Default::default() })
    }

    async fn get_object_legal_hold(
        &self,
        req: S3Request<GetObjectLegalHoldInput>,
    ) -> S3Result<S3Response<GetObjectLegalHoldOutput>> {
        let mut s = self.call("GetObjectLegalHold");
        let id = (req.input.bucket.clone(), req.input.key.clone());
        if !bucket(&mut s, &id.0)?.object_lock {
            return Err(s3_error!(InvalidRequest, "Bucket is missing Object Lock Configuration"));
        }
        object(&mut s, &id.0, &id.1)?;
        let status =
            if s.legal_hold.contains(&id) { ObjectLockLegalHoldStatus::ON } else { ObjectLockLegalHoldStatus::OFF };
        ok(GetObjectLegalHoldOutput {
            legal_hold: Some(ObjectLockLegalHold { status: Some(ObjectLockLegalHoldStatus::from_static(status)) }),
        })
    }

    async fn get_object_retention(
        &self,
        req: S3Request<GetObjectRetentionInput>,
    ) -> S3Result<S3Response<GetObjectRetentionOutput>> {
        let mut s = self.call("GetObjectRetention");
        let id = (req.input.bucket.clone(), req.input.key.clone());
        if !bucket(&mut s, &id.0)?.object_lock {
            return Err(s3_error!(InvalidRequest, "Bucket is missing Object Lock Configuration"));
        }
        object(&mut s, &id.0, &id.1)?;
        if !s.retained.contains(&id) {
            return Err(s3_error!(NoSuchObjectLockConfiguration, "no retention on this object"));
        }
        let until = SystemTime::now() + std::time::Duration::from_secs(3600);
        ok(GetObjectRetentionOutput {
            retention: Some(ObjectLockRetention {
                mode: Some(ObjectLockRetentionMode::from_static(ObjectLockRetentionMode::COMPLIANCE)),
                retain_until_date: Some(until.into()),
            }),
        })
    }
}

pub struct TestServer {
    pub s3: MemS3,
    pub addr: SocketAddr,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl TestServer {
    /// Serve a fresh in-memory S3 on an ephemeral port, with `buckets` created.
    pub async fn start(buckets: &[&str]) -> Self {
        let s3 = MemS3::new();
        for b in buckets {
            s3.create_bucket_now(b);
        }
        let mut builder = S3ServiceBuilder::new(s3.clone());
        builder.set_auth(s3s::auth::SimpleAuth::from_single(ACCESS_KEY, SECRET_KEY));
        let service = builder.build();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let http = hyper_util::server::conn::auto::Builder::new(hyper_util::rt::TokioExecutor::new());
            loop {
                let Ok((stream, _)) = listener.accept().await else { break };
                let (http, service) = (http.clone(), service.clone());
                tokio::spawn(async move {
                    let _ = http.serve_connection(hyper_util::rt::TokioIo::new(stream), service).await;
                });
            }
        });
        Self { s3, addr, task }
    }

    pub fn endpoint(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn config(&self, bucket: Option<&str>) -> S3Config {
        S3Config {
            // MinIO profile: path style and conditional writes, like this server.
            provider: S3Provider::Minio,
            endpoint: Some(self.endpoint()),
            region: None,
            access_key: ACCESS_KEY.into(),
            secret_key: SECRET_KEY.into(),
            session_token: None,
            bucket: bucket.map(str::to_string),
            prefix: String::new(),
            path_style: None,
            max_connections: 4,
        }
    }

    /// A backend with small parts so multipart paths run on kilobytes.
    pub async fn backend(&self, bucket: Option<&str>) -> S3Backend {
        S3Backend::connect(self.config(bucket)).await.unwrap().with_part_limits(MIN_PART, 1 << 20, 10_000)
    }
}
