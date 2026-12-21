//! Bandwidth limiting (XFER-20, XFER-21): token buckets that can be changed
//! while a transfer runs, stacked global → endpoint → job → file.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::Instant;

pub struct Bucket {
    /// Bytes per second; 0 means unlimited.
    rate: AtomicU64,
    state: Mutex<(f64, Instant)>,
}

impl Bucket {
    pub fn new(rate_bps: u64) -> Arc<Self> {
        Arc::new(Self { rate: AtomicU64::new(rate_bps), state: Mutex::new((0.0, Instant::now())) })
    }
    pub fn unlimited() -> Arc<Self> {
        Self::new(0)
    }
    pub fn set_rate(&self, rate_bps: u64) {
        self.rate.store(rate_bps, Ordering::Relaxed);
    }
    pub fn rate(&self) -> u64 {
        self.rate.load(Ordering::Relaxed)
    }
    /// Wait until `n` bytes may pass.
    pub async fn acquire(&self, n: u64) {
        let mut left = n as f64;
        while left > 0.0 {
            let rate = self.rate.load(Ordering::Relaxed) as f64;
            if rate <= 0.0 {
                return;
            }
            let wait = {
                let mut st = self.state.lock().await;
                let now = Instant::now();
                // Allow bursts of up to 250 ms worth of tokens.
                let cap = (rate / 4.0).max(16384.0);
                st.0 = (st.0 + now.duration_since(st.1).as_secs_f64() * rate).min(cap);
                st.1 = now;
                let take = left.min(st.0).max(0.0);
                st.0 -= take;
                left -= take;
                if left > 0.0 { Some(Duration::from_secs_f64((left.min(cap) / rate).min(0.25))) } else { None }
            };
            if let Some(w) = wait {
                tokio::time::sleep(w).await;
            }
        }
    }
}

/// A stack of buckets; all must grant.
#[derive(Clone, Default)]
pub struct Limiter {
    buckets: Vec<Arc<Bucket>>,
}

impl Limiter {
    pub fn none() -> Self {
        Self::default()
    }
    pub fn with(mut self, b: Arc<Bucket>) -> Self {
        self.buckets.push(b);
        self
    }
    pub async fn acquire(&self, n: u64) {
        for b in &self.buckets {
            b.acquire(n).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test(start_paused = true)]
    async fn limits_rate() {
        let b = Bucket::new(100_000);
        let t = tokio::time::Instant::now();
        for _ in 0..10 {
            b.acquire(50_000).await;
        }
        let secs = t.elapsed().as_secs_f64();
        assert!((4.0..6.0).contains(&secs), "500 kB at 100 kB/s took {secs}s");
    }
    #[tokio::test]
    async fn unlimited_is_instant() {
        let b = Bucket::unlimited();
        b.acquire(u64::MAX / 2).await;
    }
}
