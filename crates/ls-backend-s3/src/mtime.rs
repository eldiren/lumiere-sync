//! Modification time stored in user metadata (VFS-3), interoperable with rclone.
//!
//! rclone's S3 backend stores the modification time as user metadata
//! `X-Amz-Meta-Mtime`. In its source (`backend/s3/s3.go`):
//! `metaMtime = "mtime" // the meta key to store mtime in - e.g. X-Amz-Meta-Mtime`.
//! The value is written with `swift.TimeToFloatString` and read with
//! `swift.FloatStringToTime` (github.com/ncw/swift, `meta.go`): nanoseconds
//! printed as `%010d`, a `.` inserted nine digits from the end, trailing zeros
//! trimmed and the `.` dropped when no decimals remain. So: fixed-point decimal
//! seconds such as `1354040105.123456789`, `1600000000.5` or `1600000000`.
//! See also https://rclone.org/s3/ ("Modification times and hashes").

/// User-metadata key (sent as `x-amz-meta-mtime`).
pub(crate) const MTIME_KEY: &str = "mtime";

/// Format milliseconds since the epoch the way rclone does.
pub(crate) fn format_mtime(ms: i64) -> String {
    let neg = ms < 0;
    let abs = ms.unsigned_abs();
    let (secs, frac) = (abs / 1000, abs % 1000);
    let mut s = String::new();
    if neg {
        s.push('-');
    }
    s.push_str(&secs.to_string());
    if frac != 0 {
        let f = format!("{frac:03}");
        s.push('.');
        s.push_str(f.trim_end_matches('0'));
    }
    s
}

/// Parse decimal seconds (any number of fractional digits) into milliseconds.
/// Returns `None` for anything else; the caller then falls back to `LastModified`.
pub(crate) fn parse_mtime(s: &str) -> Option<i64> {
    let s = s.trim();
    let (neg, body) = match s.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, s.strip_prefix('+').unwrap_or(s)),
    };
    let (int, frac) = body.split_once('.').unwrap_or((body, ""));
    if int.is_empty() && frac.is_empty() {
        return None;
    }
    if !int.bytes().all(|b| b.is_ascii_digit()) || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let secs: i64 = if int.is_empty() { 0 } else { int.parse().ok()? };
    // Milliseconds are the first three fractional digits; the rest is below
    // this crate's resolution and is truncated.
    let mut ms_frac = 0i64;
    for (i, b) in frac.bytes().take(3).enumerate() {
        ms_frac += i64::from(b - b'0') * [100, 10, 1][i];
    }
    let v = secs.checked_mul(1000)?.checked_add(ms_frac)?;
    Some(if neg { -v } else { v })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_like_rclone() {
        assert_eq!(format_mtime(1_600_000_000_000), "1600000000");
        assert_eq!(format_mtime(1_600_000_000_123), "1600000000.123");
        assert_eq!(format_mtime(1_600_000_000_120), "1600000000.12");
        assert_eq!(format_mtime(1_600_000_000_005), "1600000000.005");
        assert_eq!(format_mtime(0), "0");
        assert_eq!(format_mtime(-1500), "-1.5");
    }

    #[test]
    fn parses_rclone_values() {
        assert_eq!(parse_mtime("1354040105.123456789"), Some(1_354_040_105_123));
        assert_eq!(parse_mtime("1600000000"), Some(1_600_000_000_000));
        assert_eq!(parse_mtime("1600000000.5"), Some(1_600_000_000_500));
        assert_eq!(parse_mtime("-1.5"), Some(-1500));
        assert_eq!(parse_mtime(" 12.034 "), Some(12_034));
        assert_eq!(parse_mtime(""), None);
        assert_eq!(parse_mtime("."), None);
        assert_eq!(parse_mtime("2020-01-01T00:00:00Z"), None);
        assert_eq!(parse_mtime("1e9"), None);
    }

    #[test]
    fn round_trips() {
        for ms in [0, 1, 999, 1000, 1_650_000_000_001, -1, -999, -1000, -123_456] {
            assert_eq!(parse_mtime(&format_mtime(ms)), Some(ms), "{ms}");
        }
    }
}
