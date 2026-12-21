//! Uploads: one PutObject for small objects, multipart otherwise (XFER-13).

use crate::error::map_err;
use crate::mtime::MTIME_KEY;
use crate::{Inner, Loc, md5_b64_bytes, precondition_means_exists, write_metadata};
use async_trait::async_trait;
use aws_sdk_s3::primitives::ByteStream as SdkByteStream;
use aws_sdk_s3::types::{CompletedMultipartUpload, CompletedPart};
use bytes::Bytes;
use ls_vfs::{Entry, Error, ErrorKind, PartWriter, Result, VPath, WriteLayout, WriteOptions};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::{Arc, Mutex, MutexGuard};

/// What [`PartWriter::resume_state`] persists in the journal.
#[derive(Serialize, Deserialize)]
struct ResumeState {
    upload_id: String,
    bucket: String,
    key: String,
    part_size: u64,
}

/// A part the server holds: its ETag and size.
type Parts = BTreeMap<u32, (String, u64)>;

enum Mode {
    /// The whole object fits in one part: buffered, sent by `finish`.
    Single {
        data: Mutex<Option<Bytes>>,
    },
    Multipart {
        upload_id: String,
        parts: Mutex<Parts>,
        resumed: Vec<Range<u64>>,
    },
}

pub(crate) struct S3Writer {
    inner: Arc<Inner>,
    path: VPath,
    loc: Loc,
    opts: WriteOptions,
    part_size: u64,
    mode: Mode,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // A poisoned lock only means another part's task panicked; the map itself
    // is still consistent (single inserts).
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn exists_error(path: &VPath) -> Error {
    Error::new(ErrorKind::AlreadyExists, format!("{path} already exists"))
}

pub(crate) async fn begin(inner: Arc<Inner>, path: VPath, loc: Loc, opts: WriteOptions) -> Result<Box<dyn PartWriter>> {
    // REN-6: fail before any data moves. `finish` repeats the check, as a
    // conditional request where the provider has one.
    if !opts.overwrite && inner.exists(&path, &loc).await? {
        return Err(exists_error(&path));
    }
    let resume: Option<ResumeState> = opts
        .resume
        .clone()
        .and_then(|v| serde_json::from_value(v).ok())
        .filter(|s: &ResumeState| s.bucket == loc.bucket && s.key == loc.key && s.part_size > 0);
    if let Some(state) = resume
        && let Some(held) = list_parts(&inner, &loc, &state.upload_id).await?
    {
        // The layout must match the parts already stored.
        let part_size = state.part_size;
        let parts: Parts = held.into_iter().filter(|(n, (_, len))| part_fits(*n, *len, part_size, opts.size)).collect();
        let resumed = parts
            .iter()
            .map(|(n, (_, len))| {
                let start = u64::from(*n - 1) * part_size;
                start..start + len
            })
            .collect();
        let mode = Mode::Multipart { upload_id: state.upload_id, parts: Mutex::new(parts), resumed };
        return Ok(Box::new(S3Writer { inner, path, loc, opts, part_size, mode }));
    }
    // The upload is gone (aborted or expired): start over.

    let part_size = inner.profile.part_size_for(opts.size, opts.part_size);
    if opts.size.is_some_and(|s| s <= part_size) {
        let mode = Mode::Single { data: Mutex::new(None) };
        return Ok(Box::new(S3Writer { inner, path, loc, opts, part_size, mode }));
    }
    // Multipart objects take their metadata when the upload is created.
    let metadata = write_metadata(&opts);
    let created = inner
        .client
        .create_multipart_upload()
        .bucket(&loc.bucket)
        .key(&loc.key)
        .set_content_type(opts.content_type.clone())
        .set_metadata((!metadata.is_empty()).then_some(metadata))
        .send()
        .await
        .map_err(|e| map_err(format_args!("CreateMultipartUpload {}", loc.uri()), e))?;
    let upload_id =
        created.upload_id().ok_or_else(|| Error::other("CreateMultipartUpload returned no upload id"))?.to_string();
    let mode = Mode::Multipart { upload_id, parts: Mutex::new(Parts::new()), resumed: vec![] };
    Ok(Box::new(S3Writer { inner, path, loc, opts, part_size, mode }))
}

/// Is a stored part exactly what this layout would upload as part `n`?
fn part_fits(n: u32, len: u64, part_size: u64, total: Option<u64>) -> bool {
    if n == 0 {
        return false;
    }
    let start = u64::from(n - 1) * part_size;
    match total {
        Some(total) => start < total && len == part_size.min(total - start),
        // Without a known size only full parts can be trusted.
        None => len == part_size,
    }
}

/// Parts held by an upload, or `None` if the upload no longer exists.
async fn list_parts(inner: &Inner, loc: &Loc, upload_id: &str) -> Result<Option<Parts>> {
    let mut parts = Parts::new();
    let mut marker: Option<String> = None;
    loop {
        let page = inner
            .client
            .list_parts()
            .bucket(&loc.bucket)
            .key(&loc.key)
            .upload_id(upload_id)
            .set_part_number_marker(marker.take())
            .send()
            .await;
        let page = match page {
            Ok(p) => p,
            Err(e) => {
                let e = map_err(format_args!("ListParts {}", loc.uri()), e);
                return if e.kind == ErrorKind::NotFound { Ok(None) } else { Err(e) };
            }
        };
        for p in page.parts() {
            if let (Some(n), Some(etag), Some(size)) = (p.part_number(), p.e_tag(), p.size())
                && n > 0
                && size >= 0
            {
                parts.insert(n as u32, (etag.to_string(), size as u64));
            }
        }
        let next = page.next_part_number_marker().filter(|m| !m.is_empty()).map(str::to_string);
        if page.is_truncated() != Some(true) || next.is_none() {
            return Ok(Some(parts));
        }
        marker = next;
    }
}

impl S3Writer {
    async fn abort_upload(&self, upload_id: &str) -> Result<()> {
        let r = self
            .inner
            .client
            .abort_multipart_upload()
            .bucket(&self.loc.bucket)
            .key(&self.loc.key)
            .upload_id(upload_id)
            .send()
            .await;
        match r {
            Ok(_) => Ok(()),
            Err(e) => match map_err(format_args!("AbortMultipartUpload {}", self.loc.uri()), e) {
                // Already gone.
                e if e.kind == ErrorKind::NotFound => Ok(()),
                e => Err(e),
            },
        }
    }

    /// The entry for the finished object. Built locally when the mtime is
    /// known, to spare small-file transfers a request each (XFER-14).
    async fn finished_entry(&self, size: u64, etag: Option<String>, version_id: Option<String>) -> Result<Entry> {
        let Some(mtime) = self.opts.mtime_ms else {
            // LastModified is assigned by the server.
            return self.inner.stat_file(&self.path, &self.loc).await;
        };
        let mut e = Entry::file(self.path.clone(), size);
        e.mtime_ms = Some(mtime);
        e.etag = etag;
        e.version_id = version_id.filter(|v| !v.is_empty() && v != "null");
        e.content_type = self.opts.content_type.clone();
        // The server lower-cases metadata keys.
        e.metadata = self
            .opts
            .metadata
            .iter()
            .filter(|(k, _)| !k.eq_ignore_ascii_case(MTIME_KEY))
            .map(|(k, v)| (k.to_ascii_lowercase(), v.clone()))
            .collect();
        Ok(e)
    }

    async fn put_whole(&self, data: Bytes) -> Result<Entry> {
        let size = data.len() as u64;
        let (etag, version) = self
            .inner
            .put_object(
                &self.loc,
                &self.loc.key,
                data,
                self.opts.content_type.as_deref(),
                write_metadata(&self.opts),
                !self.opts.overwrite,
            )
            .await?;
        self.finished_entry(size, etag, version).await
    }

    /// The target must not exist and the provider has no conditional write:
    /// check as late as possible. A small race remains (REN-6).
    async fn late_exists_check(&self) -> Result<()> {
        if !self.opts.overwrite
            && !self.inner.profile.conditional_put
            && self.inner.exists(&self.path, &self.loc).await?
        {
            return Err(exists_error(&self.path));
        }
        Ok(())
    }
}

#[async_trait]
impl PartWriter for S3Writer {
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
        match &self.mode {
            Mode::Single { data: slot } => {
                if offset != 0 {
                    return Err(Error::other(format!("offset {offset} is beyond the declared size")));
                }
                *lock(slot) = Some(data);
                Ok(())
            }
            Mode::Multipart { upload_id, parts, .. } => {
                let index = offset / self.part_size;
                if index >= u64::from(self.inner.profile.max_parts) {
                    return Err(Error::other(format!(
                        "part {} exceeds the limit of {}",
                        index + 1,
                        self.inner.profile.max_parts
                    )));
                }
                let number = index as u32 + 1;
                let len = data.len() as u64;
                // The server verifies every part against its Content-MD5.
                let md5 = md5_b64_bytes(data.clone()).await?;
                let out = self
                    .inner
                    .client
                    .upload_part()
                    .bucket(&self.loc.bucket)
                    .key(&self.loc.key)
                    .upload_id(upload_id)
                    .part_number(number as i32)
                    .content_length(len as i64)
                    .content_md5(md5)
                    .body(SdkByteStream::from(data))
                    .send()
                    .await
                    .map_err(|e| map_err(format_args!("UploadPart {} part {number}", self.loc.uri()), e))?;
                let etag = out.e_tag().ok_or_else(|| Error::other("UploadPart returned no ETag"))?.to_string();
                lock(parts).insert(number, (etag, len));
                Ok(())
            }
        }
    }

    async fn sync(&self) -> Result<()> {
        // A part is durable once UploadPart has returned. In single mode
        // nothing is stored before `finish`, and there is no resume state.
        Ok(())
    }

    fn resume_state(&self) -> Option<serde_json::Value> {
        match &self.mode {
            Mode::Single { .. } => None,
            Mode::Multipart { upload_id, .. } => serde_json::to_value(ResumeState {
                upload_id: upload_id.clone(),
                bucket: self.loc.bucket.clone(),
                key: self.loc.key.clone(),
                part_size: self.part_size,
            })
            .ok(),
        }
    }

    fn completed(&self) -> Vec<Range<u64>> {
        match &self.mode {
            Mode::Single { .. } => vec![],
            Mode::Multipart { resumed, .. } => resumed.clone(),
        }
    }

    async fn finish(self: Box<Self>) -> Result<Entry> {
        let (upload_id, parts) = match &self.mode {
            Mode::Single { data } => {
                let data = lock(data).take().unwrap_or_default();
                if let Some(size) = self.opts.size
                    && size != data.len() as u64
                {
                    return Err(Error::other(format!("wrote {} bytes of a declared {size}", data.len())));
                }
                self.late_exists_check().await?;
                return self.put_whole(data).await;
            }
            Mode::Multipart { upload_id, parts, .. } => (upload_id.clone(), lock(parts).clone()),
        };
        let total: u64 = parts.values().map(|(_, len)| len).sum();
        // Parts must be 1..=n without gaps, all but the last full.
        let count = parts.len() as u32;
        let contiguous = parts.keys().copied().eq(1..=count);
        let full = parts.iter().all(|(n, (_, len))| *n == count || *len == self.part_size);
        let size_ok = self.opts.size.is_none_or(|s| s == total);
        if !contiguous || !full || !size_ok {
            return Err(Error::other(format!(
                "upload of {} is incomplete: {count} parts, {total} bytes{}",
                self.path,
                self.opts.size.map(|s| format!(" of {s}")).unwrap_or_default()
            )));
        }
        if total == 0 {
            // Not every server completes an upload with no (or one empty)
            // part; an empty object is a plain PutObject.
            self.late_exists_check().await?;
            let entry = self.put_whole(Bytes::new()).await?;
            let _ = self.abort_upload(&upload_id).await;
            return Ok(entry);
        }
        self.late_exists_check().await?;
        let completed: Vec<CompletedPart> = parts
            .iter()
            .map(|(n, (etag, _))| CompletedPart::builder().part_number(*n as i32).e_tag(etag).build())
            .collect();
        let mut req = self
            .inner
            .client
            .complete_multipart_upload()
            .bucket(&self.loc.bucket)
            .key(&self.loc.key)
            .upload_id(&upload_id)
            .multipart_upload(CompletedMultipartUpload::builder().set_parts(Some(completed)).build());
        if !self.opts.overwrite && self.inner.profile.conditional_put {
            req = req.if_none_match("*");
        }
        let out = req.send().await.map_err(|e| {
            let e = map_err(format_args!("CompleteMultipartUpload {}", self.loc.uri()), e);
            if self.opts.overwrite { e } else { precondition_means_exists(e) }
        })?;
        self.finished_entry(total, out.e_tag().map(str::to_string), out.version_id().map(str::to_string)).await
    }

    async fn abort(self: Box<Self>, keep_partial: bool) -> Result<()> {
        match &self.mode {
            Mode::Multipart { upload_id, .. } if !keep_partial => self.abort_upload(upload_id).await,
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::part_fits;

    #[test]
    fn resumed_parts_must_match_the_layout() {
        // 250 bytes in parts of 100: 100, 100, 50.
        assert!(part_fits(1, 100, 100, Some(250)));
        assert!(part_fits(3, 50, 100, Some(250)));
        assert!(!part_fits(3, 100, 100, Some(250)));
        assert!(!part_fits(2, 50, 100, Some(250)));
        assert!(!part_fits(4, 0, 100, Some(250)));
        assert!(!part_fits(0, 100, 100, Some(250)));
        // Unknown size: only full parts are trusted.
        assert!(part_fits(2, 100, 100, None));
        assert!(!part_fits(2, 99, 100, None));
    }
}
