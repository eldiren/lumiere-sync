//! Mapping of SDK and service errors onto [`ls_vfs::ErrorKind`].

use aws_sdk_s3::config::http::HttpResponse;
use aws_sdk_s3::error::{ProvideErrorMetadata, SdkError};
use aws_smithy_types::error::display::DisplayErrorContext;
use ls_vfs::{Error, ErrorKind};
use std::fmt::Display;

/// Classify a service response from its HTTP status, S3 error code and message.
///
/// The code is checked first because it is more specific than the status
/// (a retention failure is an `AccessDenied` 403; `SlowDown` is a 503). HEAD
/// responses carry no body, so they fall through to the status.
pub(crate) fn classify(status: u16, code: Option<&str>, message: Option<&str>) -> ErrorKind {
    if let Some(code) = code {
        match code {
            "NoSuchKey" | "NoSuchBucket" | "NoSuchUpload" | "NoSuchVersion" | "NotFound" => return ErrorKind::NotFound,
            "InvalidAccessKeyId"
            | "SignatureDoesNotMatch"
            | "ExpiredToken"
            | "InvalidToken"
            | "TokenRefreshRequired"
            | "InvalidSecurity"
            | "NotSignedUp"
            | "MissingSecurityHeader"
            | "AuthorizationHeaderMalformed" => return ErrorKind::Auth,
            "AccessDenied" | "AllAccessDisabled" | "AccountProblem" | "InvalidObjectState" => {
                return if mentions_lock(message) { ErrorKind::Locked } else { ErrorKind::PermissionDenied };
            }
            // Assumption: names some S3-compatible servers use for retention failures.
            "ObjectLocked" | "ObjectLockedError" | "WORMProtected" => return ErrorKind::Locked,
            "PreconditionFailed" => return ErrorKind::Changed,
            "SlowDown" | "TooManyRequests" | "RequestLimitExceeded" | "Throttling" | "ThrottlingException" => {
                return ErrorKind::Throttled;
            }
            "RequestTimeout" | "InternalError" | "OperationAborted" | "ConditionalRequestConflict" => {
                return ErrorKind::Transient;
            }
            "NotImplemented" | "MethodNotAllowed" => return ErrorKind::Unsupported,
            "BucketAlreadyExists" => return ErrorKind::AlreadyExists,
            "QuotaExceeded" | "XMinioStorageFull" | "InsufficientStorage" => return ErrorKind::NoSpace,
            _ => {}
        }
    }
    match status {
        404 => ErrorKind::NotFound,
        401 => ErrorKind::Auth,
        403 => {
            if mentions_lock(message) {
                ErrorKind::Locked
            } else {
                ErrorKind::PermissionDenied
            }
        }
        412 => ErrorKind::Changed,
        429 | 503 => ErrorKind::Throttled,
        501 | 405 => ErrorKind::Unsupported,
        507 => ErrorKind::NoSpace,
        408 | 500..=599 => ErrorKind::Transient,
        _ => ErrorKind::Other,
    }
}

fn mentions_lock(message: Option<&str>) -> bool {
    let Some(m) = message else {
        return false;
    };
    let m = m.to_ascii_lowercase();
    ["object lock", "retention", "legal hold", "worm"].iter().any(|w| m.contains(w))
}

/// Convert an SDK error. `what` names the operation and target. Neither it nor
/// the SDK's error displays contain credentials (signatures live in request
/// headers, which are not part of them).
pub(crate) fn map_err<E>(what: impl Display, e: SdkError<E, HttpResponse>) -> Error
where
    E: ProvideErrorMetadata + std::error::Error + Send + Sync + 'static,
{
    match &e {
        SdkError::ServiceError(ctx) => {
            let raw = ctx.raw();
            let status = raw.status().as_u16();
            let (code, msg) = (ctx.err().code(), ctx.err().message());
            let kind = classify(status, code, msg);
            let text = match (code, msg) {
                (Some(c), Some(m)) => format!("{what}: {c}: {m} (HTTP {status})"),
                (Some(c), None) => format!("{what}: {c} (HTTP {status})"),
                (None, Some(m)) => format!("{what}: {m} (HTTP {status})"),
                (None, None) => format!("{what}: HTTP {status}"),
            };
            Error::new(kind, text).with_retry_after(retry_after(raw))
        }
        SdkError::ResponseError(ctx) => {
            let raw = ctx.raw();
            let status = raw.status().as_u16();
            let kind = match classify(status, None, None) {
                // A 2xx/3xx we could not parse is a broken response, worth another try.
                ErrorKind::Other if status < 400 => ErrorKind::Transient,
                k => k,
            };
            Error::new(kind, format!("{what}: unreadable response (HTTP {status}): {}", DisplayErrorContext(&e)))
                .with_retry_after(retry_after(raw))
        }
        SdkError::TimeoutError(_) => Error::transient(format!("{what}: timed out")),
        SdkError::DispatchFailure(_) => Error::transient(format!("{what}: {}", DisplayErrorContext(&e))),
        SdkError::ConstructionFailure(_) => {
            Error::new(ErrorKind::Other, format!("{what}: invalid request: {}", DisplayErrorContext(&e)))
        }
        _ => Error::other(format!("{what}: {}", DisplayErrorContext(&e))),
    }
}

fn retry_after(raw: &HttpResponse) -> Option<u64> {
    raw.headers().get("retry-after")?.trim().parse().ok()
}

/// One entry of a `DeleteObjects` error list.
pub(crate) fn from_code(what: impl Display, code: Option<&str>, message: Option<&str>) -> Error {
    // No per-key status exists; 400 keeps unknown codes at `Other`.
    let kind = classify(400, code, message);
    Error::new(kind, format!("{what}: {}: {}", code.unwrap_or("error"), message.unwrap_or("no details")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_win_over_status() {
        assert_eq!(classify(404, Some("NoSuchKey"), None), ErrorKind::NotFound);
        assert_eq!(classify(404, Some("NoSuchBucket"), None), ErrorKind::NotFound);
        assert_eq!(classify(403, Some("InvalidAccessKeyId"), None), ErrorKind::Auth);
        assert_eq!(classify(403, Some("SignatureDoesNotMatch"), None), ErrorKind::Auth);
        assert_eq!(classify(403, Some("AccessDenied"), Some("Access Denied")), ErrorKind::PermissionDenied);
        assert_eq!(classify(503, Some("SlowDown"), None), ErrorKind::Throttled);
        assert_eq!(classify(500, Some("InternalError"), None), ErrorKind::Transient);
        assert_eq!(classify(412, Some("PreconditionFailed"), None), ErrorKind::Changed);
        assert_eq!(classify(409, Some("ConditionalRequestConflict"), None), ErrorKind::Transient);
        assert_eq!(classify(501, Some("NotImplemented"), None), ErrorKind::Unsupported);
    }

    #[test]
    fn status_only() {
        assert_eq!(classify(404, None, None), ErrorKind::NotFound);
        assert_eq!(classify(403, None, None), ErrorKind::PermissionDenied);
        assert_eq!(classify(401, None, None), ErrorKind::Auth);
        assert_eq!(classify(412, None, None), ErrorKind::Changed);
        assert_eq!(classify(429, None, None), ErrorKind::Throttled);
        assert_eq!(classify(503, None, None), ErrorKind::Throttled);
        assert_eq!(classify(500, None, None), ErrorKind::Transient);
        assert_eq!(classify(502, None, None), ErrorKind::Transient);
        assert_eq!(classify(408, None, None), ErrorKind::Transient);
        assert_eq!(classify(400, None, None), ErrorKind::Other);
        assert_eq!(classify(400, Some("SomethingNew"), None), ErrorKind::Other);
    }

    #[test]
    fn retention_is_locked() {
        let m = Some("Access Denied because object protected by object lock.");
        assert_eq!(classify(403, Some("AccessDenied"), m), ErrorKind::Locked);
        assert_eq!(classify(403, None, Some("Object is WORM protected and cannot be overwritten")), ErrorKind::Locked);
        assert_eq!(from_code("DeleteObjects k", Some("AccessDenied"), m).kind, ErrorKind::Locked);
        assert_eq!(from_code("DeleteObjects k", Some("AccessDenied"), None).kind, ErrorKind::PermissionDenied);
        assert_eq!(from_code("DeleteObjects k", Some("InternalError"), None).kind, ErrorKind::Transient);
    }
}
