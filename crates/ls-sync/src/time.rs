//! Small calendar helpers (proleptic Gregorian, no time-zone database).

pub(crate) const DAY_MS: i64 = 86_400_000;

/// Days since 1970-01-01 for a civil date.
pub(crate) fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (i64::from(m) + 9) % 12;
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Civil date for days since 1970-01-01.
pub(crate) fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// `2026-12-18 14.30.55.123` (UTC): sortable and legal in file names everywhere.
/// The thousandths keep two runs within one second apart.
pub(crate) fn stamp(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let (y, m, d) = civil_from_days(secs.div_euclid(86_400));
    let t = secs.rem_euclid(86_400);
    format!("{y:04}-{m:02}-{d:02} {:02}.{:02}.{:02}.{:03}", t / 3600, t / 60 % 60, t % 60, ms.rem_euclid(1000))
}

/// Inverse of [`stamp`]. Names without the thousandths, as first written, are read too.
pub(crate) fn parse_stamp(s: &str) -> Option<i64> {
    let (s, thousandths) = match (s.get(..19), s.get(19..)) {
        (Some(_), Some("")) => (s, 0),
        (Some(head), Some(tail)) if tail.len() == 4 && tail.as_bytes()[1..].iter().all(u8::is_ascii_digit) => {
            (head, tail.strip_prefix('.')?.parse::<i64>().ok()?)
        }
        _ => return None,
    };
    let b = s.as_bytes();
    if b[4] != b'-' || b[7] != b'-' || b[10] != b' ' || b[13] != b'.' || b[16] != b'.' {
        return None;
    }
    let n = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, m, d, h, mi, sec) = (n(0..4)?, n(5..7)?, n(8..10)?, n(11..13)?, n(14..16)?, n(17..19)?);
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || h > 23 || mi > 59 || sec > 59 {
        return None;
    }
    Some((days_from_civil(y, m as u32, d as u32) * 86_400 + h * 3600 + mi * 60 + sec) * 1000 + thousandths)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calendar_roundtrip() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(days_from_civil(2024, 2, 29)), (2024, 2, 29));
        assert_eq!(civil_from_days(days_from_civil(1969, 12, 31)), (1969, 12, 31));
        // 2026-12-18 14:30:55 UTC
        let ms = (days_from_civil(2026, 12, 18) * 86_400 + 14 * 3600 + 30 * 60 + 55) * 1000;
        assert_eq!(stamp(ms + 7), "2026-12-18 14.30.55.007");
        assert_eq!(parse_stamp(&stamp(ms + 999)), Some(ms + 999));
        assert_eq!(parse_stamp("2026-12-18 14.30.55.1x"), None);
        assert_eq!(parse_stamp("2026-12-18 14.30.55,123"), None);
        assert_eq!(parse_stamp("2026-12-18 14.30.55"), Some(ms));
        assert_eq!(parse_stamp("2026-13-18 14.30.55"), None);
        assert_eq!(parse_stamp("nonsense"), None);
    }
}
