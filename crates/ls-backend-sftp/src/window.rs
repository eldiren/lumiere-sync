//! Sizing of the in-flight SFTP request window (XFER-12).
//!
//! To keep a link busy, about `goodput × round-trip time` bytes must be on
//! their way at any moment. We aim for twice that: while the window is what
//! limits throughput the measured goodput keeps rising and the window doubles
//! (like TCP slow start); once the link or the disks are the limit, goodput
//! stops rising and the window settles at twice the bandwidth-delay product.
//!
//! This is an independent implementation of the idea named in the spec; no
//! third-party code was ported.

use std::time::{Duration, Instant};

pub(crate) const MIN_REQUESTS: usize = 4;
pub(crate) const MAX_REQUESTS: usize = 256;
/// Upper bound of buffered bytes per transfer direction and stream. The window
/// only gets this large where the link carries it: 1 Gbit/s over 100 ms needs
/// 12 MiB on its way and twice that to find out that there is no more.
const MAX_BYTES_IN_FLIGHT: u64 = 32 << 20;
const START_REQUESTS: usize = 8;
/// Used until a round trip has been measured on the connection.
const ASSUMED_RTT: Duration = Duration::from_millis(50);

#[derive(Debug)]
pub(crate) struct Window {
    chunk: u64,
    max: usize,
    current: usize,
    sample_start: Instant,
    sample_bytes: u64,
    /// Smoothed goodput in bytes per second.
    goodput: f64,
}

impl Window {
    /// `chunk` is the size of one request in bytes.
    pub(crate) fn new(chunk: u32) -> Self {
        let chunk = u64::from(chunk.max(1));
        let max =
            usize::try_from(MAX_BYTES_IN_FLIGHT / chunk).unwrap_or(MAX_REQUESTS).clamp(MIN_REQUESTS, MAX_REQUESTS);
        Self {
            chunk,
            max,
            current: START_REQUESTS.min(max),
            sample_start: Instant::now(),
            sample_bytes: 0,
            goodput: 0.0,
        }
    }

    /// How many requests may be in flight right now.
    pub(crate) fn requests(&self) -> usize {
        self.current
    }

    /// Record `bytes` acknowledged at `now`; `rtt` is the connection's round-trip estimate.
    pub(crate) fn on_progress(&mut self, bytes: usize, rtt: Option<Duration>, now: Instant) {
        self.sample_bytes += bytes as u64;
        let rtt = rtt.unwrap_or(ASSUMED_RTT);
        let elapsed = now.saturating_duration_since(self.sample_start);
        // One sample spans at least two round trips, so it sees the effect of the last change.
        if elapsed < (rtt * 2).max(Duration::from_millis(20)) {
            return;
        }
        let rate = self.sample_bytes as f64 / elapsed.as_secs_f64();
        self.goodput = if self.goodput == 0.0 { rate } else { 0.5 * self.goodput + 0.5 * rate };
        let target_bytes = 2.0 * self.goodput * rtt.as_secs_f64();
        let target = (target_bytes / self.chunk as f64).ceil();
        let target = if target.is_finite() && target > 0.0 { target as usize } else { MIN_REQUESTS };
        // Grow at most 2x per sample; shrink gently so one slow sample does not stall the stream.
        let lowest = self.current - self.current / 4;
        let highest = self.current.saturating_mul(2);
        self.current = target.clamp(lowest, highest).clamp(MIN_REQUESTS, self.max);
        self.sample_start = now;
        self.sample_bytes = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grows_on_a_long_fat_link_and_shrinks_on_a_short_one() {
        let rtt = Duration::from_millis(100);
        let mut w = Window::new(32 * 1024);
        let mut now = Instant::now();
        // 60 MiB/s over 100 ms: twice that is more than the cap, which the window must reach.
        for _ in 0..12 {
            now += Duration::from_millis(250);
            w.on_progress(15 << 20, Some(rtt), now);
        }
        assert_eq!(w.requests(), MAX_REQUESTS);
        // Same speed on a 0.2 ms LAN needs almost nothing in flight.
        for _ in 0..40 {
            now += Duration::from_millis(250);
            w.on_progress(5 << 20, Some(Duration::from_micros(200)), now);
        }
        assert_eq!(w.requests(), MIN_REQUESTS);
    }

    #[test]
    fn large_requests_cap_the_window_by_bytes() {
        let w = Window::new(255 * 1024);
        assert!(w.max as u64 * 255 * 1024 <= MAX_BYTES_IN_FLIGHT && w.max >= MIN_REQUESTS, "{}", w.max);
        assert!(w.requests() <= w.max);
    }
}
