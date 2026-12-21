//! The connection controller (XFER-5) on virtual time.
//!
//! The source is the in-memory backend with a speed limit per connection
//! (a server that rewards more connections) or one limit shared by all
//! connections (a link or server that does not). Time is tokio's paused
//! clock, so a transfer of several minutes runs in milliseconds and every
//! run is the same.

use ls_testkit::{MemBackend, payload, vp};
use ls_xfer::*;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::Instant;

/// Connections in use, sampled once per second of virtual time.
struct Timeline {
    started: Instant,
    per_second: Mutex<Vec<usize>>,
}

impl Timeline {
    fn new() -> Arc<Self> {
        Arc::new(Self { started: Instant::now(), per_second: Mutex::new(Vec::new()) })
    }
    fn seconds(&self) -> Vec<usize> {
        self.per_second.lock().unwrap().clone()
    }
}

impl ProgressSink for Timeline {
    fn progress(&self, p: &Progress) {
        let sec = self.started.elapsed().as_secs() as usize;
        let mut v = self.per_second.lock().unwrap();
        if v.len() <= sec {
            v.resize(sec + 1, 0);
        }
        v[sec] = v[sec].max(p.connections);
    }
}

fn opts(initial: usize, max: usize) -> TransferOptions {
    TransferOptions {
        segment_threshold: 64 * 1024,
        min_split: 64 * 1024,
        initial_connections: initial,
        max_connections: max,
        ..Default::default()
    }
}

struct Run {
    seconds: f64,
    conns: Vec<usize>,
    peak: usize,
}

async fn download(src: &MemBackend, o: &TransferOptions) -> Run {
    let dst = MemBackend::posix("dst");
    let line = Timeline::new();
    let spec = TransferSpec { src: src.arc(), src_path: vp("x"), dst: dst.arc(), dst_path: vp("x"), src_entry: None };
    let t = Instant::now();
    let out = transfer_file(&spec, o, line.clone()).await.unwrap();
    let seconds = t.elapsed().as_secs_f64();
    assert_eq!(dst.get("x"), src.get("x"), "the file arrived damaged");
    // Shown with `--nocapture`: connections in use, second by second.
    eprintln!("{seconds:.1} s, peak {}: {:?}", out.connections_peak, line.seconds());
    Run { seconds, conns: line.seconds(), peak: out.connections_peak }
}

const PER_CONN: u64 = 100_000;

/// A server that gives every connection its own 100 kB/s.
fn per_connection_source(size: usize) -> MemBackend {
    let src = MemBackend::http_like("web");
    src.put("x", payload(size, 3));
    src.faults(|f| f.per_conn_bps = Some(PER_CONN));
    src
}

/// Undisturbed, a per-connection-limited server is climbed to the maximum,
/// and faster than one connection every two seconds: each probe pays off in
/// proportion, so the steps grow.
#[tokio::test(start_paused = true)]
async fn a_per_connection_limit_is_climbed_to_the_maximum_quickly() {
    let src = per_connection_source(40_000_000);
    let r = download(&src, &opts(4, 16)).await;
    assert_eq!(r.peak, 16, "connections per second: {:?}", r.conns);
    let reached = r.conns.iter().position(|&c| c == 16).unwrap();
    assert!(reached <= 12, "16 connections only after {reached} s: {:?}", r.conns);
    // 40 MB at 16 × 100 kB/s is 25 s; one connection would need 400 s.
    assert!(r.seconds < 36.0, "took {:.1} s: {:?}", r.seconds, r.conns);
    assert_eq!(src.counters().peak_conns.load(std::sync::atomic::Ordering::Relaxed), 16);
}

/// Finding F1 of docs/PERFORMANCE.md. One probe is judged on a bad sample
/// (the server is slow for two seconds). The controller steps back by one;
/// it used to leave the extra connection running, so that every later probe
/// "added" a connection that was already there, saw no gain and gave up
/// again, for the rest of the transfer.
#[tokio::test(start_paused = true)]
async fn regression_one_failed_probe_does_not_stop_growth_for_good() {
    let src = per_connection_source(60_000_000);
    let glitch = {
        let src = src.clone();
        tokio::spawn(async move {
            // The first probe is judged on seconds 2 to 4.
            tokio::time::sleep(Duration::from_millis(2_050)).await;
            src.faults(|f| f.per_conn_bps = Some(PER_CONN / 2));
            tokio::time::sleep(Duration::from_millis(2_000)).await;
            src.faults(|f| f.per_conn_bps = Some(PER_CONN));
        })
    };
    let r = download(&src, &opts(4, 16)).await;
    glitch.await.unwrap();
    assert_eq!(r.peak, 16, "it never got past the failed probe: {:?}", r.conns);
    // Stuck at 5 connections this takes about 120 s; at 16 it is 37.5 s plus the climb.
    assert!(r.seconds < 75.0, "took {:.1} s: {:?}", r.seconds, r.conns);
    // After a failed probe the extra connection really is given up.
    let after_glitch = &r.conns[5..12.min(r.conns.len())];
    assert!(after_glitch.iter().any(|&c| c <= 4), "the failed probe was not taken back: {:?}", r.conns);
}

/// A server or link with one limit for all connections: more connections
/// bring nothing, so the controller must not pile them up (XFER-5, R4).
#[tokio::test(start_paused = true)]
async fn a_shared_limit_is_not_hammered() {
    let src = MemBackend::http_like("web");
    src.put("x", payload(120_000_000, 4));
    src.faults(|f| f.total_bps = Some(1_000_000));
    let r = download(&src, &opts(4, 16)).await;
    // 120 s at 1 MB/s whatever the number of connections.
    assert!(r.seconds > 110.0 && r.seconds < 135.0, "took {:.1} s", r.seconds);
    assert!(r.peak <= 5, "it went up to {} connections: {:?}", r.peak, r.conns);
    let body = &r.conns[1..r.conns.len() - 2];
    let above = body.iter().filter(|&&c| c > 4).count();
    // A probe holds one extra connection for about two seconds; probes come
    // 10, 20, 40 and then 60 seconds apart.
    assert!(above <= 16, "{above} of {} seconds with an extra connection: {:?}", body.len(), r.conns);
    assert!(body.iter().all(|&c| c >= 4), "it fell below the starting number: {:?}", r.conns);
}

/// Extra connections help up to a point (the link carries 800 kB/s, the
/// server gives 100 kB/s per connection): the controller settles there and
/// does not go on to the maximum.
#[tokio::test(start_paused = true)]
async fn growth_stops_where_the_gain_stops() {
    let src = MemBackend::http_like("web");
    src.put("x", payload(80_000_000, 5));
    src.faults(|f| {
        f.per_conn_bps = Some(PER_CONN);
        f.total_bps = Some(800_000);
    });
    let r = download(&src, &opts(2, 32)).await;
    // The limits add up in this simulation, so 8 connections is where more stops helping.
    let late = &r.conns[r.conns.len() / 2..r.conns.len() - 2];
    let most = *late.iter().max().unwrap();
    let least = *late.iter().min().unwrap();
    assert!(least >= 6 && most <= 13, "settled between {least} and {most}: {:?}", r.conns);
    assert!(r.peak <= 13, "peak {}: {:?}", r.peak, r.conns);
}

/// The maximum is a hard limit, also while the steps are growing.
#[tokio::test(start_paused = true)]
async fn the_maximum_is_never_exceeded() {
    for max in [1, 3, 6, 7] {
        let src = per_connection_source(8_000_000);
        let r = download(&src, &opts(2.min(max), max)).await;
        assert!(r.peak <= max, "max {max}, peak {}", r.peak);
        assert!(src.counters().peak_conns.load(std::sync::atomic::Ordering::Relaxed) <= max);
        assert_eq!(r.peak, max, "max {max} was not reached: {:?}", r.conns);
    }
}

/// A server that answers "too many connections" above 3: the controller
/// comes down, stays down and still finishes.
#[tokio::test(start_paused = true)]
async fn throttling_answers_still_bring_the_number_down() {
    let src = per_connection_source(12_000_000);
    src.faults(|f| f.max_conns = Some(3));
    let mut o = opts(6, 16);
    o.retry_base_delay = Duration::from_millis(50);
    o.max_retries = 50;
    let r = download(&src, &o).await;
    let late = &r.conns[r.conns.len() / 2..];
    assert!(late.iter().all(|&c| c <= 4), "still above the server's limit late in the transfer: {:?}", r.conns);
}

/// Multipart uploads (fixed parts) use the same controller.
#[tokio::test(start_paused = true)]
async fn fixed_parts_grow_too() {
    let src = per_connection_source(24_000_000);
    let dst = MemBackend::object_store("s3");
    dst.set_part_size(256 * 1024);
    let line = Timeline::new();
    let spec = TransferSpec { src: src.arc(), src_path: vp("x"), dst: dst.arc(), dst_path: vp("x"), src_entry: None };
    let out = transfer_file(&spec, &opts(4, 12), line.clone()).await.unwrap();
    assert_eq!(dst.get("x"), src.get("x"));
    assert_eq!(out.connections_peak, 12, "{:?}", line.seconds());
}
