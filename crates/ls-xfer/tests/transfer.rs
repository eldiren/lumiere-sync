use ls_testkit::{MemBackend, payload, vp};
use ls_vfs::ErrorKind;
use ls_xfer::*;
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn spec(src: &MemBackend, sp: &str, dst: &MemBackend, dp: &str) -> TransferSpec {
    TransferSpec { src: src.arc(), src_path: vp(sp), dst: dst.arc(), dst_path: vp(dp), src_entry: None }
}

fn opts() -> TransferOptions {
    TransferOptions {
        segment_threshold: 64 * 1024,
        min_split: 16 * 1024,
        retry_base_delay: Duration::from_millis(1),
        ..Default::default()
    }
}

#[derive(Default)]
struct Rec {
    last: Mutex<Option<ResumeState>>,
    peak_conns: Mutex<usize>,
}
impl ProgressSink for Rec {
    fn progress(&self, p: &Progress) {
        let mut g = self.peak_conns.lock().unwrap();
        *g = (*g).max(p.connections);
        assert!(p.bytes_done <= p.size);
    }
    fn checkpoint(&self, s: &ResumeState) {
        *self.last.lock().unwrap() = Some(s.clone());
    }
}

#[tokio::test]
async fn segmented_download_is_correct_and_parallel() {
    let src = MemBackend::http_like("web");
    let dst = MemBackend::posix("disk");
    let data = payload(3_000_000, 1);
    src.put("big.bin", data.clone());
    let out = transfer_file(&spec(&src, "big.bin", &dst, "dl/big.bin"), &opts(), Arc::new(NoSink)).await.unwrap();
    assert_eq!(out.strategy, Strategy::Segmented);
    assert_eq!(dst.get("dl/big.bin").unwrap(), data);
    assert!(out.connections_peak >= 4, "peak {}", out.connections_peak);
    assert_eq!(dst.pending_uploads(), 0);
}

#[tokio::test]
async fn small_file_uses_single_stream() {
    let src = MemBackend::http_like("web");
    let dst = MemBackend::posix("disk");
    src.put("s.txt", payload(1000, 2));
    let out = transfer_file(&spec(&src, "s.txt", &dst, "s.txt"), &opts(), Arc::new(NoSink)).await.unwrap();
    assert_eq!(out.strategy, Strategy::SingleStream);
    assert_eq!(dst.get("s.txt").unwrap(), payload(1000, 2));
}

#[tokio::test]
async fn empty_file_everywhere() {
    for dst in [MemBackend::posix("a"), MemBackend::object_store("b"), MemBackend::ftp_like("c")] {
        let src = MemBackend::posix("src");
        src.put("e", payload(0, 0));
        transfer_file(&spec(&src, "e", &dst, "e"), &opts(), Arc::new(NoSink)).await.unwrap();
        assert_eq!(dst.get("e").unwrap().len(), 0);
    }
}

#[tokio::test]
async fn multipart_upload_roundtrip() {
    let src = MemBackend::posix("disk");
    let dst = MemBackend::object_store("s3");
    dst.set_part_size(100_000);
    let data = payload(1_234_567, 3);
    src.put("up.bin", data.clone());
    let out = transfer_file(&spec(&src, "up.bin", &dst, "k/up.bin"), &opts(), Arc::new(NoSink)).await.unwrap();
    assert_eq!(out.strategy, Strategy::MultipartParts);
    assert_eq!(dst.get("k/up.bin").unwrap(), data);
}

#[tokio::test]
async fn sequential_destination_gets_ordered_writes() {
    let src = MemBackend::posix("disk");
    let dst = MemBackend::ftp_like("ftp");
    let data = payload(900_000, 4);
    src.put("f.bin", data.clone());
    let out = transfer_file(&spec(&src, "f.bin", &dst, "f.bin"), &opts(), Arc::new(NoSink)).await.unwrap();
    assert_eq!(out.strategy, Strategy::SingleStream);
    assert_eq!(dst.get("f.bin").unwrap(), data);
}

#[tokio::test]
async fn same_endpoint_uses_server_copy_without_moving_bytes() {
    let b = MemBackend::object_store("s3");
    b.put("a.bin", payload(500_000, 5));
    let out = transfer_file(&spec(&b, "a.bin", &b, "b.bin"), &opts(), Arc::new(NoSink)).await.unwrap();
    assert_eq!(out.strategy, Strategy::ServerCopy);
    assert_eq!(b.counters().bytes_read.load(std::sync::atomic::Ordering::Relaxed), 0);
    assert_eq!(b.get("b.bin").unwrap(), payload(500_000, 5));
}

#[tokio::test]
async fn transient_read_failures_are_retried() {
    let src = MemBackend::http_like("web");
    let dst = MemBackend::posix("disk");
    let data = payload(2_000_000, 6);
    src.put("x", data.clone());
    src.faults(|f| f.fail_read_after = Some((50_000, 4)));
    transfer_file(&spec(&src, "x", &dst, "x"), &opts(), Arc::new(NoSink)).await.unwrap();
    assert_eq!(dst.get("x").unwrap(), data);
}

#[tokio::test]
async fn truncated_bodies_are_detected_and_retried() {
    let src = MemBackend::http_like("web");
    let dst = MemBackend::posix("disk");
    let data = payload(400_000, 7);
    src.put("x", data.clone());
    src.faults(|f| f.truncate_reads_at = Some(300_000));
    let mut o = opts();
    o.max_retries = 2;
    let e = transfer_file(&spec(&src, "x", &dst, "x"), &o, Arc::new(NoSink)).await.unwrap_err();
    assert!(e.message.contains("gave up"), "{e}");
    assert!(!dst.exists("x"), "a truncated file must never appear under its final name");
}

#[tokio::test]
async fn permanent_errors_fail_fast() {
    let src = MemBackend::http_like("web");
    let dst = MemBackend::posix("disk");
    src.put("x", payload(500_000, 8));
    src.faults(|f| {
        f.fail_read_after = Some((10_000, 100));
        f.kind = Some(ErrorKind::PermissionDenied);
    });
    let e = transfer_file(&spec(&src, "x", &dst, "x"), &opts(), Arc::new(NoSink)).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::PermissionDenied);
    assert!(!dst.exists("x"));
}

#[tokio::test]
async fn acceleration_beats_single_stream_on_per_connection_limit() {
    // Server limits each connection to 1 MB/s. 3 MB should take ~3 s on one
    // connection and well under half of that on several.
    let src = MemBackend::http_like("web");
    src.put("x", payload(3_000_000, 9));
    src.faults(|f| f.per_conn_bps = Some(1_000_000));

    let dst1 = MemBackend::posix("d1");
    let mut single = opts();
    single.max_connections = 1;
    single.initial_connections = 1;
    let t = std::time::Instant::now();
    transfer_file(&spec(&src, "x", &dst1, "x"), &single, Arc::new(NoSink)).await.unwrap();
    let one = t.elapsed().as_secs_f64();

    let dst8 = MemBackend::posix("d8");
    let mut multi = opts();
    multi.initial_connections = 8;
    multi.max_connections = 8;
    let t = std::time::Instant::now();
    transfer_file(&spec(&src, "x", &dst8, "x"), &multi, Arc::new(NoSink)).await.unwrap();
    let eight = t.elapsed().as_secs_f64();
    assert_eq!(dst8.get("x"), dst1.get("x"));
    assert!(eight * 3.0 < one, "8 connections took {eight:.2}s vs {one:.2}s for one");
}

#[tokio::test]
async fn cancel_then_resume_transfers_only_the_rest() {
    let src = MemBackend::http_like("web");
    let dst = MemBackend::posix("disk");
    let data = payload(4_000_000, 10);
    src.put("x", data.clone());
    // Slow enough that even 16 connections are not done when the transfer is cancelled.
    src.faults(|f| f.per_conn_bps = Some(250_000));
    let rec = Arc::new(Rec::default());
    let o = opts();
    let cancel = o.cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(600)).await;
        cancel.cancel();
    });
    let e = transfer_file(&spec(&src, "x", &dst, "x"), &o, rec.clone()).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::Cancelled);
    assert!(!dst.exists("x"));
    let state = rec.last.lock().unwrap().clone().expect("a checkpoint was written");
    let done: u64 = state.completed.iter().map(|r| r.end - r.start).sum();
    assert!(done > 0 && done < data.len() as u64, "partial progress: {done}");

    src.faults(|f| f.per_conn_bps = None);
    let before = src.counters().bytes_read.load(std::sync::atomic::Ordering::Relaxed);
    let mut o2 = opts();
    o2.resume = Some(state);
    transfer_file(&spec(&src, "x", &dst, "x"), &o2, Arc::new(NoSink)).await.unwrap();
    let after = src.counters().bytes_read.load(std::sync::atomic::Ordering::Relaxed);
    assert_eq!(dst.get("x").unwrap(), data);
    assert!(
        after - before <= data.len() as u64 - done + 64 * 1024,
        "resume re-read {} bytes, {} were left",
        after - before,
        data.len() as u64 - done
    );
}

#[tokio::test]
async fn resume_refuses_changed_source() {
    let src = MemBackend::http_like("web");
    let dst = MemBackend::posix("disk");
    src.put("x", payload(1_000_000, 11));
    src.faults(|f| f.per_conn_bps = Some(50_000));
    let rec = Arc::new(Rec::default());
    let o = opts();
    let cancel = o.cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(1300)).await;
        cancel.cancel();
    });
    let _ = transfer_file(&spec(&src, "x", &dst, "x"), &o, rec.clone()).await.unwrap_err();
    let state = rec.last.lock().unwrap().clone().unwrap();
    // Same size, new content, new ETag.
    src.put("x", payload(1_000_000, 12));
    let mut o2 = opts();
    o2.resume = Some(state);
    let e = transfer_file(&spec(&src, "x", &dst, "x"), &o2, Arc::new(NoSink)).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::Changed);
}

#[tokio::test]
async fn source_changing_mid_transfer_is_caught() {
    let src = MemBackend::http_like("web");
    let dst = MemBackend::posix("disk");
    // Streams that are already open keep serving the old version, which is
    // consistent. The change must be caught when a new connection opens.
    src.put("x", payload(2_000_000, 13));
    src.faults(|f| f.per_conn_bps = Some(200_000));
    let s2 = src.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        s2.put("x", payload(2_000_000, 14));
        // Force reconnects so workers notice.
        s2.faults(|f| f.fail_read_after = Some((1, 50)));
    });
    let mut o = opts();
    o.initial_connections = 1;
    let e = transfer_file(&spec(&src, "x", &dst, "x"), &o, Arc::new(NoSink)).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::Changed, "{e}");
    assert!(!dst.exists("x"));
}

#[tokio::test]
async fn throttling_reduces_connections_but_completes() {
    let src = MemBackend::http_like("web");
    let dst = MemBackend::posix("disk");
    let data = payload(2_000_000, 15);
    src.put("x", data.clone());
    src.faults(|f| {
        f.max_conns = Some(2);
        f.per_conn_bps = Some(4_000_000);
    });
    let mut o = opts();
    o.max_retries = 50;
    transfer_file(&spec(&src, "x", &dst, "x"), &o, Arc::new(NoSink)).await.unwrap();
    assert_eq!(dst.get("x").unwrap(), data);
}

#[tokio::test]
async fn read_back_verification_reports_level() {
    let src = MemBackend::posix("a");
    let dst = MemBackend::posix("b");
    src.put("x", payload(300_000, 16));
    let mut o = opts();
    o.verify = VerifyMode::ReadBack;
    let out = transfer_file(&spec(&src, "x", &dst, "x"), &o, Arc::new(NoSink)).await.unwrap();
    assert_eq!(out.verified, VerifyLevel::ReadBack);
    let out = transfer_file(&spec(&src, "x", &dst, "y"), &opts(), Arc::new(NoSink)).await.unwrap();
    assert_eq!(out.verified, VerifyLevel::SizeOnly, "a size check must not be reported as more");
}

#[tokio::test]
async fn no_overwrite_is_respected() {
    let src = MemBackend::posix("a");
    let dst = MemBackend::posix("b");
    src.put("x", payload(100, 17));
    dst.put("x", payload(50, 18));
    let mut o = opts();
    o.overwrite = false;
    let e = transfer_file(&spec(&src, "x", &dst, "x"), &o, Arc::new(NoSink)).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::AlreadyExists);
    assert_eq!(dst.get("x").unwrap(), payload(50, 18));
}

#[tokio::test]
async fn mtime_is_preserved() {
    let src = MemBackend::posix("a");
    let dst = MemBackend::posix("b");
    src.put_at("x", payload(100, 19), Some(1_234_567_000));
    transfer_file(&spec(&src, "x", &dst, "x"), &opts(), Arc::new(NoSink)).await.unwrap();
    assert_eq!(dst.arc().stat(&vp("x")).await.unwrap().mtime_ms, Some(1_234_567_000));
}
