//! Storj "automatic" mode (BE-8): uploads go through the S3 gateway, which
//! avoids the upload expansion of client-side erasure coding; everything
//! else uses the native path, where the encryption key never leaves this
//! computer for reads and where a move is a single operation.

use async_trait::async_trait;
use bytes::Bytes;
use ls_vfs::{
    AbandonedUpload, Backend, ByteStream, Capabilities, Checksum, ChecksumKind, DeleteItem, DynBackend, Entry,
    EntryStream, PartWriter, Result, ShareLink, VPath, VersionPin, WriteLayout, WriteOptions,
};
use std::ops::Range;

pub struct StorjAuto {
    native: DynBackend,
    gateway: DynBackend,
    caps: Capabilities,
}

impl StorjAuto {
    /// Both backends must be rooted at the same bucket and prefix.
    pub fn new(native: DynBackend, gateway: DynBackend) -> Self {
        let mut caps = native.capabilities().clone();
        caps.parallel_write = gateway.capabilities().parallel_write;
        // Links are signed by the gateway, which holds the key already.
        caps.share_links = gateway.capabilities().share_links;
        caps.share_gives_key = gateway.capabilities().share_gives_key;
        Self { native, gateway, caps }
    }
}

/// Reports the finished object as the native side sees it, so version pins
/// and later comparisons use one consistent identity.
struct AutoWriter {
    inner: Box<dyn PartWriter>,
    native: DynBackend,
    path: VPath,
}

#[async_trait]
impl PartWriter for AutoWriter {
    fn layout(&self) -> WriteLayout {
        self.inner.layout()
    }
    async fn write_at(&self, offset: u64, data: Bytes) -> Result<()> {
        self.inner.write_at(offset, data).await
    }
    async fn sync(&self) -> Result<()> {
        self.inner.sync().await
    }
    fn resume_state(&self) -> Option<serde_json::Value> {
        self.inner.resume_state()
    }
    fn completed(&self) -> Vec<Range<u64>> {
        self.inner.completed()
    }
    async fn finish(self: Box<Self>) -> Result<Entry> {
        let this = *self;
        let written = this.inner.finish().await?;
        match this.native.stat(&this.path).await {
            Ok(e) if e.size == written.size => Ok(e),
            _ => Ok(written),
        }
    }
    async fn abort(self: Box<Self>, keep_partial: bool) -> Result<()> {
        self.inner.abort(keep_partial).await
    }
}

#[async_trait]
impl Backend for StorjAuto {
    fn capabilities(&self) -> &Capabilities {
        &self.caps
    }
    fn endpoint_id(&self) -> String {
        self.native.endpoint_id()
    }
    fn full_path(&self, p: &VPath) -> VPath {
        self.native.full_path(p)
    }
    fn display_name(&self) -> String {
        format!("{} (automatic)", self.native.display_name())
    }
    async fn stat(&self, p: &VPath) -> Result<Entry> {
        self.native.stat(p).await
    }
    fn list(&self, p: &VPath, recursive: bool) -> EntryStream {
        self.native.list(p, recursive)
    }
    fn lists_real_times(&self) -> bool {
        self.native.lists_real_times()
    }
    fn list_with_times(&self, p: &VPath, recursive: bool) -> EntryStream {
        self.native.list_with_times(p, recursive)
    }
    async fn read_range(&self, p: &VPath, r: Range<u64>, pin: &VersionPin) -> Result<ByteStream> {
        self.native.read_range(p, r, pin).await
    }
    async fn begin_write(&self, p: &VPath, o: WriteOptions) -> Result<Box<dyn PartWriter>> {
        let inner = self.gateway.begin_write(p, o).await?;
        Ok(Box::new(AutoWriter { inner, native: self.native.clone(), path: p.clone() }))
    }
    async fn mkdir(&self, p: &VPath) -> Result<()> {
        self.native.mkdir(p).await
    }
    async fn delete(&self, items: &[DeleteItem]) -> Vec<Result<()>> {
        self.native.delete(items).await
    }
    async fn native_rename(&self, from: &VPath, to: &VPath, overwrite: bool) -> Result<()> {
        self.native.native_rename(from, to, overwrite).await
    }
    async fn server_copy(&self, from: &VPath, to: &VPath, pin: &VersionPin) -> Result<Entry> {
        self.native.server_copy(from, to, pin).await
    }
    async fn checksum(&self, p: &VPath, kind: ChecksumKind) -> Result<Option<Checksum>> {
        self.native.checksum(p, kind).await
    }
    async fn set_mtime(&self, p: &VPath, mtime_ms: i64) -> Result<()> {
        self.native.set_mtime(p, mtime_ms).await
    }
    async fn free_space(&self, p: &VPath) -> Result<Option<u64>> {
        self.native.free_space(p).await
    }
    async fn share_link(&self, p: &VPath, expires_secs: u64) -> Result<ShareLink> {
        // Presigned links come from the gateway.
        self.gateway.share_link(p, expires_secs).await
    }
    async fn delete_blocked(&self, p: &VPath) -> Result<bool> {
        self.gateway.delete_blocked(p).await
    }
    async fn list_abandoned_uploads(&self) -> Result<Vec<AbandonedUpload>> {
        let mut v = self.native.list_abandoned_uploads().await?;
        v.extend(self.gateway.list_abandoned_uploads().await.unwrap_or_default());
        Ok(v)
    }
    async fn abort_abandoned_upload(&self, u: &AbandonedUpload) -> Result<()> {
        if self.native.abort_abandoned_upload(u).await.is_ok() {
            return Ok(());
        }
        self.gateway.abort_abandoned_upload(u).await
    }
    async fn close(&self) {
        self.native.close().await;
        self.gateway.close().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_are_offered_as_the_gateway_makes_them() {
        let caps = |links, key| {
            let b = ls_testkit::MemBackend::storj_like("s");
            b.caps_mut(|c| (c.share_links, c.share_gives_key) = (links, key));
            std::sync::Arc::new(b) as DynBackend
        };
        let both = StorjAuto::new(caps(true, true), caps(true, false));
        assert!(both.capabilities().share_links && !both.capabilities().share_gives_key);
        assert!(!StorjAuto::new(caps(true, true), caps(false, false)).capabilities().share_links);
    }
}
