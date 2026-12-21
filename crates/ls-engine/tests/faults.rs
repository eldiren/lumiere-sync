//! Fault injection through `ls-testkit`, end to end through the engine
//! (spec §12.2): a disk that fills up, a source that changes, connections
//! that drop, and a destination that slows everything down, each in the
//! middle of a multi-part transfer.
//!
//! The faults are injected by a `Gate` around the real backend, so the same
//! tests run against an in-memory file system, an in-memory object store with
//! multipart uploads, and a real folder on the local disk.
//!
//! In every case: nothing incomplete or mixed is ever found under the final
//! name, the failure is reported in words, and once the fault is gone a
//! retry finishes the job with the right content and leaves nothing behind.

use bytes::Bytes;
use ls_backends::LocalBackend;
use ls_engine::*;
use ls_testkit::gate::{Gate, GateOp, GateVerdict};
use ls_testkit::{MemBackend, payload, vp};
use ls_vfs::{DynBackend, Error, ErrorKind};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

const SIZE: usize = 600 * 1024;

fn settings() -> EngineSettings {
    EngineSettings {
        segment_threshold: 64 * 1024,
        min_split: 16 * 1024,
        retry_base_delay: Duration::from_millis(1),
        retries: 2,
        ..Default::default()
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Dst {
    /// Writes at offsets into a temporary file, then a rename.
    FileSystem,
    /// A multipart upload.
    ObjectStore,
    /// A real folder.
    LocalDisk,
}

struct Rig {
    engine: Engine,
    src: MemBackend,
    gate_src: Gate,
    gate_dst: Gate,
    mem_dst: Option<MemBackend>,
    root: PathBuf,
    _dir: tempfile::TempDir,
}

impl Rig {
    fn new(kind: Dst) -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("dst");
        std::fs::create_dir_all(&root).unwrap();
        let src = MemBackend::posix("a");
        let (mem_dst, dst): (Option<MemBackend>, DynBackend) = match kind {
            Dst::FileSystem => {
                let m = MemBackend::posix("b");
                (Some(m.clone()), m.arc())
            }
            Dst::ObjectStore => {
                let m = MemBackend::object_store("b");
                m.set_part_size(32 * 1024);
                (Some(m.clone()), m.arc())
            }
            Dst::LocalDisk => (None, Arc::new(LocalBackend::rooted(root.clone()))),
        };
        // Nobody throws this switch here: the gates only inject errors.
        let switch = Arc::new(AtomicBool::new(false));
        let gate_src = Gate::new(src.arc(), switch.clone());
        let gate_dst = Gate::new(dst, switch);
        let resolver = MapResolver::new().with("a", gate_src.arc()).with("b", gate_dst.arc());
        let journal = Journal::open(&dir.path().join("journal.sqlite")).unwrap();
        let engine = Engine::open(journal, Arc::new(resolver), settings()).unwrap();
        Rig { engine, src, gate_src, gate_dst, mem_dst, root, _dir: dir }
    }

    /// Everything at the destination, temporary files included.
    fn dst_tree(&self) -> BTreeMap<String, Bytes> {
        match &self.mem_dst {
            Some(m) => m.tree(),
            None => {
                let mut out = BTreeMap::new();
                let mut stack = vec![self.root.clone()];
                while let Some(d) = stack.pop() {
                    for e in std::fs::read_dir(&d).unwrap().flatten() {
                        let p = e.path();
                        if p.is_dir() {
                            stack.push(p);
                        } else {
                            let rel = p.strip_prefix(&self.root).unwrap().to_string_lossy().replace('\\', "/");
                            out.insert(rel, Bytes::from(std::fs::read(&p).unwrap()));
                        }
                    }
                }
                out
            }
        }
    }

    fn unfinished_uploads(&self) -> usize {
        self.mem_dst.as_ref().map_or(0, |m| m.pending_uploads())
    }

    /// The invariant of every test here: under the final name there is nothing,
    /// or one of the complete versions; never a part, never a mixture.
    fn final_name_is_clean(&self, versions: &[&Bytes], when: &str) {
        if let Some(found) = self.dst_tree().get("out/big.bin") {
            assert!(
                versions.contains(&found),
                "{when}: {} bytes under the final name that are no complete version of the file",
                found.len()
            );
        }
    }

    fn nothing_left_behind(&self, when: &str) {
        let extra: Vec<String> = self.dst_tree().into_keys().filter(|k| k != "out/big.bin").collect();
        assert!(extra.is_empty(), "{when}: left behind at the destination: {extra:?}");
        assert_eq!(self.unfinished_uploads(), 0, "{when}: an unfinished upload was left behind");
    }

    async fn copy(&self) -> JobId {
        let mut spec =
            JobSpec::copy(vec![Location::new("a", vp("big.bin"))], Dest::Exact(Location::new("b", vp("out/big.bin"))));
        spec.options.non_interactive = true;
        self.engine.submit(spec).await.unwrap()
    }

    async fn wait(&self, id: JobId) -> JobView {
        tokio::time::timeout(Duration::from_secs(30), self.engine.wait(id)).await.expect("the job ends").unwrap()
    }

    fn failure(&self, id: JobId) -> String {
        let items = self.engine.failed_items(id, 10).unwrap();
        assert_eq!(items.len(), 1, "exactly the one file failed");
        items[0].error.clone().expect("a failed item says why")
    }
}

const ALL: [Dst; 3] = [Dst::FileSystem, Dst::ObjectStore, Dst::LocalDisk];

fn no_space() -> Error {
    Error::new(ErrorKind::NoSpace, "There is not enough space on the disk")
}

/// The disk fills up after `after` bytes of a multi-part download.
async fn disk_full(kind: Dst, after: u64) {
    let r = Rig::new(kind);
    let data = payload(SIZE, 41);
    r.src.put("big.bin", data.clone());
    r.gate_dst.set_hook(Box::new(move |c| match c.op {
        GateOp::Write if c.written + c.len > after => GateVerdict::Fail(no_space()),
        _ => GateVerdict::Pass,
    }));
    let id = r.copy().await;
    let job = r.wait(id).await;
    let when = format!("{kind:?}, disk full after {after} bytes");
    assert!(matches!(job.state, JobState::Failed | JobState::PartlyFailed), "{when}: the job ended {:?}", job.state);
    let why = r.failure(id);
    assert!(why.to_lowercase().contains("space"), "{when}: the reason given was {why:?}");
    // SAFE-1: no file under the final name.
    assert!(!r.dst_tree().contains_key("out/big.bin"), "{when}: a file exists under the final name");
    // A full disk is not worth hammering: a handful of attempts at most.
    let attempts = r.gate_dst.mutations().iter().filter(|(op, _)| *op == GateOp::BeginWrite).count();
    assert!(attempts <= 3, "{when}: {attempts} attempts on a full disk");

    // Space is freed: the same job can be retried, and finishes.
    r.gate_dst.clear_hook();
    r.engine.retry(id).unwrap();
    let job = r.wait(id).await;
    assert_eq!(job.state, JobState::Done, "{when}: after the retry: {:?}", job.error);
    assert_eq!(r.dst_tree().get("out/big.bin"), Some(&data), "{when}: wrong content after the retry");
    r.nothing_left_behind(&when);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_full_disk_in_the_middle_of_a_download_leaves_no_file() {
    for kind in ALL {
        for after in [0, 1, 100 * 1024, 300 * 1024, SIZE as u64 - 1] {
            disk_full(kind, after).await;
        }
    }
}

/// The disk is full at the very last step: every byte is written, the file cannot be completed.
#[tokio::test(flavor = "multi_thread")]
async fn a_full_disk_at_the_last_step_leaves_no_file() {
    for kind in ALL {
        for failing in [GateOp::Sync, GateOp::Finish] {
            let r = Rig::new(kind);
            let data = payload(SIZE, 42);
            r.src.put("big.bin", data.clone());
            r.gate_dst.set_hook(Box::new(move |c| {
                if c.op == failing { GateVerdict::Fail(no_space()) } else { GateVerdict::Pass }
            }));
            let id = r.copy().await;
            let job = r.wait(id).await;
            let when = format!("{kind:?}, disk full at {failing:?}");
            if job.state == JobState::Done {
                // This kind of destination never makes that call.
                assert_eq!(r.dst_tree().get("out/big.bin"), Some(&data), "{when}");
                continue;
            }
            assert!(r.failure(id).to_lowercase().contains("space"), "{when}");
            assert!(!r.dst_tree().contains_key("out/big.bin"), "{when}: a file exists under the final name");
            r.gate_dst.clear_hook();
            r.engine.retry(id).unwrap();
            assert_eq!(r.wait(id).await.state, JobState::Done, "{when}");
            assert_eq!(r.dst_tree().get("out/big.bin"), Some(&data), "{when}");
            r.nothing_left_behind(&when);
        }
    }
}

/// The source is replaced by a different file of the same size while it is
/// being read (a changed ETag, in HTTP terms). The two versions must never be
/// spliced together (XFER-2).
async fn source_changes(kind: Dst, at_read: u64) {
    let r = Rig::new(kind);
    let (old, new) = (payload(SIZE, 43), payload(SIZE, 44));
    r.src.put_at("big.bin", old.clone(), Some(1_000_000));
    // Slow enough that the change lands while parts are still open.
    r.src.faults(|f| f.per_conn_bps = Some(3_000_000));
    let (src, new2, reads) = (r.src.clone(), new.clone(), Arc::new(AtomicU64::new(0)));
    r.gate_src.set_hook(Box::new(move |c| {
        if c.op == GateOp::ReadChunk && reads.fetch_add(1, Ordering::SeqCst) + 1 == at_read {
            src.put_at("big.bin", new2.clone(), Some(2_000_000));
        }
        GateVerdict::Pass
    }));
    let id = r.copy().await;
    let job = r.wait(id).await;
    let when = format!("{kind:?}, source replaced at read {at_read}");
    r.final_name_is_clean(&[&old, &new], &when);
    match job.state {
        // The transfer noticed and started over, or the change came after the last byte was read.
        JobState::Done => {}
        JobState::Failed | JobState::PartlyFailed => {
            let why = r.failure(id);
            assert!(why.to_lowercase().contains("chang"), "{when}: the reason given was {why:?}");
            assert!(!r.dst_tree().contains_key("out/big.bin"), "{when}: a file was kept although the transfer failed");
            r.engine.retry(id).unwrap();
            let job = r.wait(id).await;
            assert_eq!(job.state, JobState::Done, "{when}: after the retry: {:?}", job.error);
            // The retry reads the file as it is now.
            assert_eq!(r.dst_tree().get("out/big.bin"), Some(&new), "{when}: the retry did not start over");
        }
        other => panic!("{when}: the job ended {other:?}"),
    }
    r.final_name_is_clean(&[&old, &new], &when);
    r.nothing_left_behind(&when);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_source_that_changes_mid_transfer_is_never_spliced() {
    for kind in ALL {
        for at_read in [1, 2, 5, 12] {
            source_changes(kind, at_read).await;
        }
    }
}

/// Failing case found by `a_source_that_changes_mid_transfer_is_never_spliced`:
/// the retry of an item that failed with "changed" used what the scan had
/// recorded about the source, so it failed the same way for ever.
#[tokio::test(flavor = "multi_thread")]
async fn regression_an_item_that_failed_because_its_source_changed_can_be_retried() {
    for kind in ALL {
        let r = Rig::new(kind);
        let (old, new) = (payload(SIZE, 47), payload(SIZE + 5, 48));
        r.src.put_at("big.bin", old.clone(), Some(1_000_000));
        // The source is replaced after the scan, just before the first byte is read.
        let (src, new2, once) = (r.src.clone(), new.clone(), AtomicBool::new(false));
        r.gate_dst.set_hook(Box::new(move |c| {
            if c.op == GateOp::BeginWrite && !once.swap(true, Ordering::SeqCst) {
                src.put_at("big.bin", new2.clone(), Some(2_000_000));
            }
            GateVerdict::Pass
        }));
        let id = r.copy().await;
        let job = r.wait(id).await;
        assert!(matches!(job.state, JobState::Failed | JobState::PartlyFailed), "{kind:?}: {:?}", job.state);
        assert!(r.failure(id).to_lowercase().contains("chang"), "{kind:?}: {}", r.failure(id));
        assert!(!r.dst_tree().contains_key("out/big.bin"), "{kind:?}");
        r.engine.retry(id).unwrap();
        let job = r.wait(id).await;
        assert_eq!(job.state, JobState::Done, "{kind:?}: after the retry: {:?}", r.engine.failed_items(id, 1).unwrap());
        assert_eq!(r.dst_tree().get("out/big.bin"), Some(&new), "{kind:?}");
        assert_eq!(job.done_bytes, new.len() as u64, "{kind:?}: the totals follow the file as it is now");
        r.nothing_left_behind(&format!("{kind:?}"));
    }
}

/// Failing case found by `a_full_disk_at_the_last_step_leaves_no_file`: when
/// the last step (flush, rename, completing an upload) failed for good, the
/// temporary file or unfinished upload was left behind with nothing pointing to it.
#[tokio::test(flavor = "multi_thread")]
async fn regression_a_failed_last_step_leaves_no_partial_behind() {
    for kind in ALL {
        let r = Rig::new(kind);
        r.src.put("big.bin", payload(SIZE, 49));
        r.gate_dst.set_hook(Box::new(|c| {
            if c.op == GateOp::Finish { GateVerdict::Fail(no_space()) } else { GateVerdict::Pass }
        }));
        let id = r.copy().await;
        let job = r.wait(id).await;
        assert!(matches!(job.state, JobState::Failed | JobState::PartlyFailed), "{kind:?}: {:?}", job.state);
        // Not retried, not cancelled: the job is simply left as failed.
        assert!(r.dst_tree().is_empty(), "{kind:?}: left behind: {:?}", r.dst_tree().keys());
        assert_eq!(r.unfinished_uploads(), 0, "{kind:?}: an unfinished upload was left behind");
    }
}

/// Every few reads the connection drops; every few writes the destination
/// asks us to slow down. The job still finishes, with the right bytes.
#[tokio::test(flavor = "multi_thread")]
async fn dropped_connections_and_throttling_are_ridden_out() {
    for kind in ALL {
        let r = Rig::new(kind);
        let data = payload(SIZE, 45);
        r.src.put("big.bin", data.clone());
        let (reads, writes) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
        let (dropped, slowed) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
        let d2 = dropped.clone();
        r.gate_src.set_hook(Box::new(move |c| {
            // The first twelve drops, one read in seven.
            if c.op == GateOp::ReadChunk
                && reads.fetch_add(1, Ordering::SeqCst) % 7 == 3
                && d2.load(Ordering::SeqCst) < 12
            {
                d2.fetch_add(1, Ordering::SeqCst);
                return GateVerdict::Fail(Error::transient("connection reset by peer"));
            }
            GateVerdict::Pass
        }));
        let s2 = slowed.clone();
        r.gate_dst.set_hook(Box::new(move |c| {
            if c.op == GateOp::Write && writes.fetch_add(1, Ordering::SeqCst) % 9 == 4 && s2.load(Ordering::SeqCst) < 6
            {
                s2.fetch_add(1, Ordering::SeqCst);
                return GateVerdict::Fail(Error::new(ErrorKind::Throttled, "slow down"));
            }
            GateVerdict::Pass
        }));
        let mut spec =
            JobSpec::copy(vec![Location::new("a", vp("big.bin"))], Dest::Exact(Location::new("b", vp("out/big.bin"))));
        spec.options.non_interactive = true;
        let id = r.engine.submit(spec).await.unwrap();
        let job = r.wait(id).await;
        let when = format!("{kind:?}");
        r.final_name_is_clean(&[&data], &when);
        if job.state != JobState::Done {
            // Out of patience is allowed; a wrong or partial file is not. The retry must then finish.
            r.gate_src.clear_hook();
            r.gate_dst.clear_hook();
            r.engine.retry(id).unwrap();
            assert_eq!(r.wait(id).await.state, JobState::Done, "{when}");
        }
        assert!(dropped.load(Ordering::SeqCst) > 0, "{when}: no connection was dropped; the test tested nothing");
        assert_eq!(r.dst_tree().get("out/big.bin"), Some(&data), "{when}");
        r.nothing_left_behind(&when);
    }
}

/// A disk reported as too small stops the job before a byte is written.
#[tokio::test(flavor = "multi_thread")]
async fn a_disk_known_to_be_too_small_is_not_started_on() {
    let r = Rig::new(Dst::LocalDisk);
    r.src.put("big.bin", payload(SIZE, 46));
    r.gate_dst.set_free_space(Some(SIZE as u64 / 2));
    let id = r.copy().await;
    let job = r.wait(id).await;
    assert!(matches!(job.state, JobState::Failed | JobState::PartlyFailed), "{:?}", job.state);
    let why = job.error.clone().unwrap_or_else(|| r.failure(id));
    assert!(why.to_lowercase().contains("space"), "{why}");
    assert!(r.dst_tree().is_empty(), "something was written: {:?}", r.dst_tree().keys());
    assert_eq!(r.src.counters().bytes_read.load(Ordering::Relaxed), 0, "the source was read for nothing");
}
