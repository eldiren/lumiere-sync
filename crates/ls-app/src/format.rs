//! Text for numbers, dates and states. No UI types here, so everything is unit-tested.

use ls_engine::{JobKind, JobState, JobView};
use ls_vfs::EntryKind;

/// Sizes the same way the command line prints them: binary multiples, one decimal.
pub fn human(n: u64) -> String {
    const U: [&str; 5] = ["bytes", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 { format!("{n} bytes") } else { format!("{v:.1} {}", U[i]) }
}

pub fn human_rate(bps: f64) -> String {
    format!("{}/s", human(bps.max(0.0) as u64))
}

/// A speed limit as shown in the status bar and settings; 0 means none.
pub fn limit_text(bps: u64) -> String {
    if bps == 0 { "no limit".into() } else { human_rate(bps as f64) }
}

/// What a speed-limit field shows for a stored value: empty for "no limit".
pub fn limit_field(bps: u64) -> String {
    if bps == 0 {
        String::new()
    } else if bps.is_multiple_of(1 << 20) {
        format!("{}M", bps >> 20)
    } else if bps.is_multiple_of(1 << 10) {
        format!("{}k", bps >> 10)
    } else {
        bps.to_string()
    }
}

/// Parse a speed-limit field: empty or 0 is "no limit", otherwise `500k`, `20M`, `1.5G` or plain bytes.
pub fn parse_limit(s: &str) -> Result<u64, String> {
    let t = s.trim();
    if t.is_empty() {
        return Ok(0);
    }
    ls_config::parse_size(t).ok_or_else(|| {
        format!("\"{t}\" is not a speed. Use a number such as 500k or 20M, or leave it empty for no limit.")
    })
}

/// Parse a whole number inside `min..=max`, naming the field in the error.
pub fn parse_count(s: &str, what: &str, min: usize, max: usize) -> Result<usize, String> {
    match s.trim().parse::<usize>() {
        Ok(n) if (min..=max).contains(&n) => Ok(n),
        _ => Err(format!("{what} must be a whole number from {min} to {max}.")),
    }
}

pub fn date(ms: Option<i64>) -> String {
    ms.and_then(chrono::DateTime::from_timestamp_millis)
        .map(|t| t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default()
}

/// Time left, or empty when it cannot be estimated.
pub fn eta(job: &JobView) -> String {
    if job.rate_bps < 1.0 || job.total_bytes <= job.done_bytes {
        return String::new();
    }
    let secs = ((job.total_bytes - job.done_bytes) as f64 / job.rate_bps) as u64;
    if secs >= 3600 {
        format!("about {} h {:02} min left", secs / 3600, secs % 3600 / 60)
    } else if secs >= 60 {
        format!("about {} min left", secs.div_ceil(60))
    } else {
        format!("about {} s left", secs.max(1))
    }
}

/// Progress from 0 to 100, by bytes when sizes are known and by items otherwise.
pub fn percent(job: &JobView) -> f32 {
    let p = if job.state == JobState::Done {
        100.0
    } else if job.total_bytes > 0 {
        job.done_bytes as f64 * 100.0 / job.total_bytes as f64
    } else if job.total_items > 0 {
        (job.done_items + job.skipped_items) as f64 * 100.0 / job.total_items as f64
    } else {
        0.0
    };
    p.clamp(0.0, 100.0) as f32
}

pub fn state_label(s: JobState) -> &'static str {
    match s {
        JobState::Queued => "Waiting",
        JobState::Scanning => "Looking through folders",
        JobState::Running => "Running",
        JobState::Paused => "Paused",
        JobState::NeedsAttention => "Needs attention",
        JobState::Done => "Done",
        JobState::PartlyFailed => "Finished with errors",
        JobState::Failed => "Failed",
        JobState::Cancelled => "Cancelled",
    }
}

pub fn kind_label(k: JobKind) -> &'static str {
    match k {
        JobKind::Copy => "Copy",
        JobKind::Move => "Move",
        JobKind::Delete => "Delete",
        JobKind::Download => "Download",
        JobKind::Batch => "Sync",
    }
}

/// One line under a job's name: counts, sizes, speed and time left.
pub fn progress_line(job: &JobView) -> String {
    match job.state {
        JobState::Queued => return "Waiting for its turn".into(),
        JobState::Scanning => return format!("Looking through folders: {} items so far", job.total_items),
        _ => {}
    }
    let mut parts = vec![format!("{} of {} items", job.done_items + job.skipped_items, job.total_items)];
    if job.total_bytes > 0 {
        parts.push(format!("{} of {}", human(job.done_bytes.min(job.total_bytes)), human(job.total_bytes)));
    }
    if job.state == JobState::Running {
        if job.rate_bps >= 1.0 {
            parts.push(human_rate(job.rate_bps));
        }
        let e = eta(job);
        if !e.is_empty() {
            parts.push(e);
        }
    }
    if job.failed_items > 0 {
        parts.push(format!("{} failed", job.failed_items));
    }
    if job.skipped_items > 0 {
        parts.push(format!("{} skipped", job.skipped_items));
    }
    parts.join("  ·  ")
}

/// The "Kind" column of a file list.
pub fn entry_kind(kind: EntryKind, name: &str) -> String {
    match kind {
        EntryKind::Dir => "Folder".into(),
        EntryKind::Symlink => "Link".into(),
        EntryKind::File => match name.rsplit_once('.') {
            Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() && ext.len() <= 8 => {
                format!("{} file", ext.to_ascii_uppercase())
            }
            _ => "File".into(),
        },
    }
}

/// "1 item" / "3 items".
pub fn items(n: usize) -> String {
    if n == 1 { "1 item".into() } else { format!("{n} items") }
}

/// `text`, with the middle left out if it is longer than `max` characters.
pub fn shorten(text: &str, max: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max {
        return text.to_string();
    }
    let head = max / 2;
    let tail = max - head - 1;
    chars[..head].iter().chain(&['…']).chain(&chars[chars.len() - tail..]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ls_engine::{JobSpec, Location};
    use ls_vfs::VPath;

    fn job(state: JobState) -> JobView {
        JobView {
            rolling_back: false,
            link_expired: false,
            queue_position: None,
            id: 1,
            kind: JobKind::Copy,
            label: "x".into(),
            state,
            created_ms: 0,
            finished_ms: None,
            error: None,
            total_items: 4,
            done_items: 1,
            failed_items: 0,
            skipped_items: 1,
            total_bytes: 4096,
            done_bytes: 1024,
            scan_done: true,
            move_method: None,
            rate_bps: 1024.0,
            spec: JobSpec::delete(vec![Location::local(VPath::root())]),
        }
    }

    #[test]
    fn long_texts_lose_their_middle() {
        assert_eq!(shorten("short", 5), "short");
        assert_eq!(shorten("abcdefghij", 7), "abc…hij");
        assert_eq!(shorten("ääääöööö", 5).chars().count(), 5);
    }

    #[test]
    fn sizes_match_the_command_line() {
        assert_eq!(human(0), "0 bytes");
        assert_eq!(human(1023), "1023 bytes");
        assert_eq!(human(1024), "1.0 KiB");
        assert_eq!(human(1536), "1.5 KiB");
        assert_eq!(human(5 << 20), "5.0 MiB");
        assert_eq!(human(3 << 30), "3.0 GiB");
        assert_eq!(human_rate(2048.0), "2.0 KiB/s");
    }

    #[test]
    fn limits_round_trip() {
        assert_eq!(parse_limit(""), Ok(0));
        assert_eq!(parse_limit(" 20M "), Ok(20 << 20));
        assert_eq!(parse_limit("500k"), Ok(500 << 10));
        assert!(parse_limit("fast").is_err());
        assert_eq!(limit_field(0), "");
        assert_eq!(limit_field(20 << 20), "20M");
        assert_eq!(limit_field(500 << 10), "500k");
        assert_eq!(limit_field(1000), "1000");
        assert_eq!(parse_limit(&limit_field(3 << 20)), Ok(3 << 20));
        assert_eq!(limit_text(0), "no limit");
        assert_eq!(limit_text(1 << 20), "1.0 MiB/s");
    }

    #[test]
    fn counts_are_bounded() {
        assert_eq!(parse_count("8", "Connections per file", 1, 32), Ok(8));
        assert!(parse_count("0", "Connections per file", 1, 32).is_err());
        assert!(parse_count("33", "Connections per file", 1, 32).is_err());
        assert!(parse_count("many", "Connections per file", 1, 32).unwrap_err().contains("Connections per file"));
    }

    #[test]
    fn progress_and_eta() {
        let j = job(JobState::Running);
        assert_eq!(percent(&j), 25.0);
        assert_eq!(eta(&j), "about 3 s left");
        let line = progress_line(&j);
        assert!(line.contains("2 of 4 items"), "{line}");
        assert!(line.contains("1.0 KiB of 4.0 KiB"), "{line}");
        assert!(line.contains("1.0 KiB/s"), "{line}");
        assert!(line.contains("1 skipped"), "{line}");

        let mut slow = job(JobState::Running);
        slow.total_bytes = 10 << 30;
        slow.rate_bps = (1 << 20) as f64;
        assert_eq!(eta(&slow), "about 2 h 50 min left");

        let mut idle = job(JobState::Paused);
        idle.rate_bps = 0.0;
        assert_eq!(eta(&idle), "");
        assert_eq!(percent(&job(JobState::Done)), 100.0);

        let mut by_items = job(JobState::Running);
        by_items.total_bytes = 0;
        by_items.done_bytes = 0;
        assert_eq!(percent(&by_items), 50.0);
        assert_eq!(progress_line(&job(JobState::Queued)), "Waiting for its turn");
    }

    #[test]
    fn kinds() {
        assert_eq!(entry_kind(EntryKind::Dir, "a.b"), "Folder");
        assert_eq!(entry_kind(EntryKind::File, "reel.mov"), "MOV file");
        assert_eq!(entry_kind(EntryKind::File, ".gitignore"), "File");
        assert_eq!(entry_kind(EntryKind::File, "README"), "File");
        assert_eq!(items(1), "1 item");
        assert_eq!(items(2), "2 items");
    }
}
