//! Provider profiles (BE-5): differences between S3 implementations as data.
//!
//! Each fact below is tagged `verified` (checked against the provider's
//! official documentation or source on 2026-12-18) or `assumed` (not stated in
//! the documentation we could reach; a conservative value was chosen).

use serde::{Deserialize, Serialize};

pub(crate) const MIB: u64 = 1 << 20;
pub(crate) const GIB: u64 = 1 << 30;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash, Serialize, Deserialize)]
pub enum S3Provider {
    Aws,
    StorjGateway,
    BackblazeB2,
    CloudflareR2,
    Wasabi,
    Minio,
    Custom,
}

impl S3Provider {
    pub const ALL: [S3Provider; 7] = [
        S3Provider::Aws,
        S3Provider::StorjGateway,
        S3Provider::BackblazeB2,
        S3Provider::CloudflareR2,
        S3Provider::Wasabi,
        S3Provider::Minio,
        S3Provider::Custom,
    ];
}

/// Provider differences recorded as data (BE-5), not scattered `if`s.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ProviderProfile {
    /// Endpoint used when the configuration gives none.
    pub default_endpoint: Option<&'static str>,
    /// Endpoint pattern with a `{region}` placeholder, used when the
    /// configuration gives a region but no endpoint.
    pub endpoint_template: Option<&'static str>,
    pub default_region: &'static str,
    pub force_path_style: bool,
    /// Largest object one `CopyObject` call may copy (BE-6). `None` = no limit known.
    pub max_single_copy: Option<u64>,
    /// `UploadPartCopy` is available for copies above `max_single_copy` (BE-6).
    pub upload_part_copy: bool,
    /// Part sizes are rounded up to a multiple of this (0 = no alignment).
    pub part_align: u64,
    pub min_part: u64,
    pub max_part: u64,
    pub max_parts: u32,
    /// Part size used when the caller does not ask for one.
    pub default_part: u64,
    /// Part size for `UploadPartCopy`.
    pub copy_part: u64,
    pub supports_versioning: bool,
    pub supports_object_lock: bool,
    /// `If-None-Match: *` on PutObject and CompleteMultipartUpload (REN-6).
    pub conditional_put: bool,
    /// Largest `DeleteObjects` request.
    pub delete_batch: usize,
    /// The ETag of a single-part, non-SSE-KMS/SSE-C object is the MD5 of its
    /// content (SAFE-3). When false, `checksum()` never reports an MD5.
    pub etag_is_md5: bool,
}

/// Baseline that mirrors AWS S3.
const AWS: ProviderProfile = ProviderProfile {
    default_endpoint: None, // resolved from the region by the SDK
    endpoint_template: None,
    default_region: "us-east-1",
    force_path_style: false,
    // verified: "copy of your object up to 5 GB in size in a single atomic action"
    // (docs.aws.amazon.com/AmazonS3/latest/API/API_CopyObject.html)
    max_single_copy: Some(5 * GIB),
    upload_part_copy: true,
    part_align: 0,
    // verified: "Part size 5 MiB to 5 GiB", 10,000 parts (userguide/qfacts.html)
    min_part: 5 * MIB,
    max_part: 5 * GIB,
    max_parts: 10_000,
    default_part: 16 * MIB,
    copy_part: GIB,
    supports_versioning: true,
    supports_object_lock: true,
    // verified: PutObject and CompleteMultipartUpload accept `If-None-Match: *`,
    // failing with 412 (userguide/conditional-writes.html)
    conditional_put: true,
    // verified: "up to 1,000 keys" (API_DeleteObjects.html)
    delete_batch: 1000,
    etag_is_md5: true,
};

impl S3Provider {
    pub fn profile(self) -> ProviderProfile {
        match self {
            S3Provider::Aws => AWS,
            S3Provider::StorjGateway => ProviderProfile {
                // verified: storj.dev/dcs/api/s3/s3-compatible-gateway
                default_endpoint: Some("https://gateway.storjshare.io"),
                // assumed: the gateway does not care which region is signed.
                default_region: "us-east-1",
                // assumed: path style works on every gateway deployment.
                force_path_style: true,
                // verified: CopyObject "limited to approximately 671 GB" and "will not
                // fail on objects that exceed 5 GB" (storj.dev/dcs/api/s3/s3-compatibility).
                // Decimal GB is used because it is the smaller reading.
                max_single_copy: Some(671_000_000_000),
                // verified: UploadPartCopy is "Enabled on-request" (same page), so it is
                // not relied upon (BE-6).
                upload_part_copy: false,
                // verified: "We recommend 64MB" parts, matching Storj segments
                // (storj.dev/dcs/api/s3/multipart-upload/multipart-part-size).
                part_align: 64 * MIB,
                default_part: 64 * MIB,
                copy_part: 64 * MIB,
                // verified: minimum part 5 MiB, 10000 parts. assumed: 5 GiB maximum.
                // verified: versioning and Object Lock APIs are listed as supported.
                // assumed: conditional writes are unsupported (not documented).
                conditional_put: false,
                // assumed: the gateway's ETag is not documented to be an MD5, so
                // it is never offered as a checksum (SAFE-3).
                etag_is_md5: false,
                ..AWS
            },
            S3Provider::BackblazeB2 => ProviderProfile {
                // verified: "s3.<region>.backblazeb2.com"
                // (backblaze.com/apidocs/introduction-to-the-s3-compatible-api)
                endpoint_template: Some("https://s3.{region}.backblazeb2.com"),
                // assumed: a commonly issued region; accounts differ.
                default_region: "us-west-004",
                // assumed: CopyObject limit equals AWS's 5 GB (not documented).
                // verified: UploadPartCopy exists; parts "from 5 MB to 5 GB"; 10,000 parts.
                // verified: buckets are always versioned; Object Lock is available.
                // assumed: `If-None-Match` is unsupported (absent from the PutObject
                // header list; third-party reports say it is rejected).
                conditional_put: false,
                ..AWS
            },
            S3Provider::CloudflareR2 => ProviderProfile {
                // verified: endpoint is "https://<ACCOUNT_ID>.r2.cloudflarestorage.com",
                // so it must be configured; region is "auto"
                // (developers.cloudflare.com/r2/api/s3/api/).
                default_region: "auto",
                // assumed: CopyObject limit of 5 GiB (the limits page gives 5 GiB for
                // single-part uploads and for copying into a part).
                // verified: UploadPartCopy implemented; multipart 5 MiB to 5 GiB,
                // 10,000 parts, "All parts except the last must be the same size"
                // (this backend always uses equal parts).
                // verified: bucket versioning and Object Lock APIs are unimplemented.
                supports_versioning: false,
                supports_object_lock: false,
                // verified: `If-None-Match` on PutObject and CompleteMultipartUpload.
                conditional_put: true,
                // assumed: DeleteObjects takes 1000 keys like AWS.
                ..AWS
            },
            S3Provider::Wasabi => ProviderProfile {
                // verified: us-east-1 is "s3.wasabisys.com"; other regions are
                // "s3.<region>.wasabisys.com" (docs.wasabi.com service URLs).
                default_endpoint: Some("https://s3.wasabisys.com"),
                endpoint_template: Some("https://s3.{region}.wasabisys.com"),
                // assumed: copy limit, UploadPartCopy, part limits and delete batch
                // match AWS; Wasabi's API reference is silent on them.
                // assumed: conditional writes are unsupported (not documented).
                conditional_put: false,
                ..AWS
            },
            S3Provider::Minio => ProviderProfile {
                // assumed: MinIO deployments are addressed path-style unless a
                // domain is configured on the server.
                force_path_style: true,
                // verified: CopyObject is refused only above the 5 TiB object limit
                // (`isMaxObjectSize` in cmd/object-handlers.go, `globalMaxObjectSize`).
                max_single_copy: Some(5 * 1024 * GIB),
                // verified: 5 MiB minimum part, 10000 parts, `maxDeleteList = 1000`,
                // CopyObjectPart, versioning and object lock handlers exist, and
                // `If-None-Match` is checked on PutObject/CompleteMultipartUpload.
                // The 5 GiB maximum part is kept although MinIO allows more.
                ..AWS
            },
            S3Provider::Custom => ProviderProfile {
                // assumed: an unknown server behaves like AWS, is reached
                // path-style and lacks conditional writes.
                force_path_style: true,
                conditional_put: false,
                ..AWS
            },
        }
    }
}

impl ProviderProfile {
    /// Endpoint URL for a configuration without an explicit endpoint.
    /// `None` means "let the SDK resolve it" (AWS) or "must be configured".
    pub fn endpoint_for(&self, region: Option<&str>) -> Option<String> {
        match (region, self.endpoint_template) {
            (Some(r), Some(t)) if r != self.default_region || self.default_endpoint.is_none() => {
                Some(t.replace("{region}", r))
            }
            _ => self.default_endpoint.map(str::to_string),
        }
    }

    /// Part size for an upload of `size` bytes (XFER-13): the requested or
    /// default size, raised so the object fits in `max_parts`, aligned and
    /// clamped to the provider's limits.
    pub fn part_size_for(&self, size: Option<u64>, requested: Option<u64>) -> u64 {
        self.fit_parts(size, requested.unwrap_or(self.default_part), requested.is_none())
    }

    /// Part size for an `UploadPartCopy` of `size` bytes.
    pub fn copy_part_size_for(&self, size: u64) -> u64 {
        self.fit_parts(Some(size), self.copy_part, true)
    }

    fn fit_parts(&self, size: Option<u64>, wanted: u64, align: bool) -> u64 {
        let mut ps = wanted;
        if let Some(size) = size {
            ps = ps.max(size.div_ceil(u64::from(self.max_parts.max(1))));
        }
        if align && self.part_align > 0 {
            ps = ps.div_ceil(self.part_align) * self.part_align;
        }
        ps.clamp(self.min_part, self.max_part.max(self.min_part))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aws_and_storj_copy_methods_are_opposite() {
        // BE-6
        let aws = S3Provider::Aws.profile();
        assert_eq!(aws.max_single_copy, Some(5 * GIB));
        assert!(aws.upload_part_copy);
        let storj = S3Provider::StorjGateway.profile();
        assert_eq!(storj.max_single_copy, Some(671_000_000_000));
        assert!(!storj.upload_part_copy);
        assert_eq!(storj.part_align, 64 * MIB);
        assert_eq!(storj.default_endpoint, Some("https://gateway.storjshare.io"));
    }

    #[test]
    fn every_profile_is_sane() {
        for p in S3Provider::ALL {
            let pr = p.profile();
            assert!(pr.min_part >= 5 * MIB, "{p:?}");
            assert!(pr.min_part <= pr.default_part && pr.default_part <= pr.max_part, "{p:?}");
            assert!(pr.copy_part >= pr.min_part && pr.copy_part <= pr.max_part, "{p:?}");
            assert!(pr.max_parts > 0 && pr.max_parts <= 10_000, "{p:?}");
            assert!(pr.delete_batch > 0 && pr.delete_batch <= 1000, "{p:?}");
            assert!(!pr.default_region.is_empty(), "{p:?}");
            if pr.part_align > 0 {
                assert_eq!(pr.default_part % pr.part_align, 0, "{p:?}");
            }
            if let Some(e) = pr.default_endpoint {
                assert!(e.starts_with("https://"), "{p:?}");
            }
            // Object Lock needs versioning.
            assert!(!pr.supports_object_lock || pr.supports_versioning, "{p:?}");
        }
    }

    #[test]
    fn provider_specifics() {
        let r2 = S3Provider::CloudflareR2.profile();
        assert_eq!(r2.default_region, "auto");
        assert!(r2.conditional_put && !r2.supports_versioning && !r2.supports_object_lock);
        assert_eq!(r2.endpoint_for(None), None);
        assert!(S3Provider::Minio.profile().force_path_style);
        assert!(S3Provider::Minio.profile().conditional_put);
        assert!(!S3Provider::Aws.profile().force_path_style);
        assert!(!S3Provider::BackblazeB2.profile().conditional_put);
        assert!(!S3Provider::StorjGateway.profile().etag_is_md5);
        assert!(S3Provider::Aws.profile().etag_is_md5);
    }

    #[test]
    fn endpoints() {
        assert_eq!(S3Provider::Aws.profile().endpoint_for(Some("eu-west-1")), None);
        let b2 = S3Provider::BackblazeB2.profile();
        assert_eq!(
            b2.endpoint_for(Some("eu-central-003")).as_deref(),
            Some("https://s3.eu-central-003.backblazeb2.com")
        );
        assert_eq!(b2.endpoint_for(None), None);
        let w = S3Provider::Wasabi.profile();
        assert_eq!(w.endpoint_for(None).as_deref(), Some("https://s3.wasabisys.com"));
        assert_eq!(w.endpoint_for(Some("us-east-1")).as_deref(), Some("https://s3.wasabisys.com"));
        assert_eq!(w.endpoint_for(Some("eu-central-1")).as_deref(), Some("https://s3.eu-central-1.wasabisys.com"));
        assert_eq!(S3Provider::Custom.profile().endpoint_for(Some("x")), None);
    }

    #[test]
    fn part_sizes() {
        let aws = S3Provider::Aws.profile();
        assert_eq!(aws.part_size_for(Some(100 * MIB), None), 16 * MIB);
        // Requests are clamped to the limits.
        assert_eq!(aws.part_size_for(Some(100 * MIB), Some(1)), 5 * MIB);
        assert_eq!(aws.part_size_for(None, Some(100 * GIB)), 5 * GIB);
        // A 1 TiB object needs parts above the default to fit in 10,000.
        let ps = aws.part_size_for(Some(1024 * GIB), None);
        assert!(ps > 16 * MIB && (1024 * GIB).div_ceil(ps) <= 10_000);
        // ... even when the caller asked for a size that is too small.
        let ps = aws.part_size_for(Some(1024 * GIB), Some(8 * MIB));
        assert!((1024 * GIB).div_ceil(ps) <= 10_000);
        // Storj parts are multiples of 64 MiB.
        let storj = S3Provider::StorjGateway.profile();
        assert_eq!(storj.part_size_for(Some(10 * GIB), None), 64 * MIB);
        let ps = storj.part_size_for(Some(1000 * GIB), None);
        assert_eq!(ps % (64 * MIB), 0);
        assert!((1000 * GIB).div_ceil(ps) <= 10_000);
        assert_eq!(aws.copy_part_size_for(20 * GIB), GIB);
    }

    #[test]
    fn provider_serializes_by_name() {
        assert_eq!(serde_json::to_string(&S3Provider::StorjGateway).unwrap(), "\"StorjGateway\"");
        assert_eq!(serde_json::from_str::<S3Provider>("\"CloudflareR2\"").unwrap(), S3Provider::CloudflareR2);
    }
}
