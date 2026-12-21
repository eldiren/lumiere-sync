use ls_engine::*;
use ls_testkit::{MemBackend, payload, vp};
use ls_vfs::ErrorKind;
use ls_vfs::ops::MoveMethod;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

fn settings() -> EngineSettings {
    EngineSettings {
        segment_threshold: 64 * 1024,
        min_split: 16 * 1024,
        retry_base_delay: Duration::from_millis(1),
        ..Default::default()
    }
}

struct Rig {
    engine: Engine,
    a: MemBackend,
    b: MemBackend,
    journal: PathBuf,
    _dir: Option<tempfile::TempDir>,
}

fn open(journal: &std::path::Path, a: &MemBackend, b: &MemBackend, s: EngineSettings) -> Engine {
    let r = MapResolver::new().with("a", a.arc()).with("b", b.arc());
    Engine::open(Journal::open(journal).unwrap(), Arc::new(r), s).unwrap()
}

fn rig_with(a: MemBackend, b: MemBackend, s: EngineSettings) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("journal.sqlite");
    let engine = open(&journal, &a, &b, s);
    Rig { engine, a, b, journal, _dir: Some(dir) }
}

fn rig(a: MemBackend, b: MemBackend) -> Rig {
    rig_with(a, b, settings())
}

fn at(remote: &str, path: &str) -> Location {
    Location::new(remote, vp(path))
}

fn quiet(mut spec: JobSpec) -> JobSpec {
    spec.options.non_interactive = true;
    spec
}

async fn wait_for(mut f: impl FnMut() -> bool, what: &str) {
    for _ in 0..2000 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("timed out waiting for {what}");
}

fn tree(b: &MemBackend, prefix: &str, files: usize, size: usize) {
    for i in 0..files {
        b.put(&format!("{prefix}/d{}/f{i}.bin", i % 5), payload(size + i, i as u64));
    }
}

#[tokio::test]
async fn copies_a_tree_and_reports_totals() {
    let r = rig(MemBackend::posix("a"), MemBackend::posix("b"));
    tree(&r.a, "src", 40, 3000);
    r.a.put("src/big.bin", payload(600_000, 99));
    let mut events = r.engine.subscribe();
    let id = r.engine.submit(quiet(JobSpec::copy(vec![at("a", "src")], Dest::Into(at("b", "out"))))).await.unwrap();
    let job = r.engine.wait(id).await.unwrap();
    assert_eq!(job.state, JobState::Done, "{:?}", job.error);
    assert_eq!(job.failed_items, 0);
    assert_eq!(job.done_bytes, job.total_bytes);
    for (p, data) in r.a.tree() {
        assert_eq!(r.b.get(&format!("out/{p}")).as_ref(), Some(&data), "{p}");
    }
    // The big file was segmented and says how it was verified (SAFE-5, UI-8).
    let items = r.engine.items(id, 0, 1000).unwrap();
    let big = items.iter().find(|i| i.display_name() == "big.bin").unwrap();
    let out = big.outcome.as_ref().unwrap();
    assert_eq!(out.strategy, Some(ls_xfer::Strategy::Segmented));
    assert!(out.verified.is_some() && !out.why.is_empty());
    let mut saw_done = false;
    while let Ok(e) = events.try_recv() {
        if let Event::Job(j) = e {
            saw_done |= j.state == JobState::Done;
        }
    }
    assert!(saw_done);
}

#[tokio::test]
async fn object_store_destination_gets_markers_only_for_empty_folders() {
    let r = rig(MemBackend::posix("a"), MemBackend::object_store("b"));
    r.a.put("src/full/x.txt", "x");
    r.a.arc().mkdir(&vp("src/empty")).await.unwrap();
    let id = r.engine.submit(quiet(JobSpec::copy(vec![at("a", "src")], Dest::Into(at("b", ""))))).await.unwrap();
    assert_eq!(r.engine.wait(id).await.unwrap().state, JobState::Done);
    assert_eq!(r.b.get("src/full/x.txt").unwrap(), "x");
    let b = r.b.arc();
    assert!(b.stat(&vp("src/empty")).await.unwrap().is_dir());
    let mkdirs = r.engine.items(id, 0, 100).unwrap().into_iter().filter(|i| i.op == Op::Mkdir).count();
    assert_eq!(mkdirs, 1, "only the empty folder needs a marker");
}

async fn conflict_run(policy: ConflictPolicy) -> (Rig, JobView) {
    let r = rig(MemBackend::posix("a"), MemBackend::posix("b"));
    r.a.put_at("f.txt", "new content", Some(2_000_000));
    r.b.put_at("f.txt", "old", Some(1_000_000));
    let spec = quiet(JobSpec::copy(vec![at("a", "f.txt")], Dest::Into(at("b", "")))).with(|o| o.conflict = policy);
    let id = r.engine.submit(spec).await.unwrap();
    let j = r.engine.wait(id).await.unwrap();
    (r, j)
}

#[tokio::test]
async fn conflict_policies() {
    let (r, j) = conflict_run(ConflictPolicy::Skip).await;
    assert_eq!((j.state, j.skipped_items), (JobState::Done, 1));
    assert_eq!(r.b.get("f.txt").unwrap(), "old");

    let (r, j) = conflict_run(ConflictPolicy::Overwrite).await;
    assert_eq!(j.state, JobState::Done);
    assert_eq!(r.b.get("f.txt").unwrap(), "new content");

    let (r, j) = conflict_run(ConflictPolicy::OverwriteIfNewer).await;
    assert_eq!(j.state, JobState::Done);
    assert_eq!(r.b.get("f.txt").unwrap(), "new content");

    let (r, j) = conflict_run(ConflictPolicy::Rename).await;
    assert_eq!(j.state, JobState::Done);
    assert_eq!(r.b.get("f.txt").unwrap(), "old");
    assert_eq!(r.b.get("f (2).txt").unwrap(), "new content");

    // CLI-3: without a terminal a question is a failure, and nothing is overwritten.
    let (r, j) = conflict_run(ConflictPolicy::Ask).await;
    assert_eq!(j.state, JobState::Failed);
    assert!(j.error.unwrap().contains("already exists"));
    assert_eq!(r.b.get("f.txt").unwrap(), "old");
}

#[tokio::test]
async fn older_source_does_not_replace_newer_file() {
    let r = rig(MemBackend::posix("a"), MemBackend::posix("b"));
    r.a.put_at("f.txt", "stale", Some(1_000_000));
    r.b.put_at("f.txt", "fresh", Some(9_000_000));
    let spec = quiet(JobSpec::copy(vec![at("a", "f.txt")], Dest::Into(at("b", ""))))
        .with(|o| o.conflict = ConflictPolicy::OverwriteIfNewer);
    let id = r.engine.submit(spec).await.unwrap();
    assert_eq!(r.engine.wait(id).await.unwrap().skipped_items, 1);
    assert_eq!(r.b.get("f.txt").unwrap(), "fresh");
}

#[tokio::test]
async fn asking_once_can_apply_to_the_rest() {
    let r = rig(MemBackend::posix("a"), MemBackend::posix("b"));
    for i in 0..6 {
        r.a.put(&format!("src/f{i}"), format!("new{i}"));
        r.b.put(&format!("src/f{i}"), "old");
    }
    let id = r.engine.submit(JobSpec::copy(vec![at("a", "src")], Dest::Into(at("b", "")))).await.unwrap();
    let e = r.engine.clone();
    wait_for(|| !e.pending_questions().is_empty(), "a question").await;
    let q = r.engine.pending_questions().remove(0);
    assert!(matches!(q.kind, QuestionKind::Conflict { .. }) && q.can_apply_to_all);
    r.engine.answer(q.id, Answer { choice: Choice::Overwrite, apply_to_all: true }).unwrap();
    let j = r.engine.wait(id).await.unwrap();
    assert_eq!(j.state, JobState::Done);
    assert!(r.engine.pending_questions().is_empty(), "asked only once");
    for i in 0..6 {
        assert_eq!(r.b.get(&format!("src/f{i}")).unwrap(), format!("new{i}"));
    }
}

#[tokio::test]
async fn pause_and_resume_a_running_transfer() {
    let r = rig(MemBackend::posix("a"), MemBackend::posix("b"));
    let data = payload(1_500_000, 7);
    r.a.put("big.bin", data.clone());
    r.a.faults(|f| f.per_conn_bps = Some(150_000));
    let id = r.engine.submit(quiet(JobSpec::copy(vec![at("a", "big.bin")], Dest::Into(at("b", ""))))).await.unwrap();
    let e = r.engine.clone();
    wait_for(|| e.job(id).unwrap().unwrap().done_bytes > 100_000, "some progress").await;
    r.engine.pause(id).unwrap();
    let j = r.engine.wait(id).await.unwrap();
    assert_eq!(j.state, JobState::Paused);
    assert!(r.b.get("big.bin").is_none(), "nothing appears under the final name early (SAFE-1)");
    let before = r.a.counters().bytes_read.load(Ordering::Relaxed);
    r.a.faults(|f| f.per_conn_bps = None);
    r.engine.resume(id).unwrap();
    let j = r.engine.wait(id).await.unwrap();
    assert_eq!(j.state, JobState::Done, "{:?}", j.error);
    assert_eq!(r.b.get("big.bin").unwrap(), data);
    let reread = r.a.counters().bytes_read.load(Ordering::Relaxed) - before;
    assert!(reread < data.len() as u64, "resume continued instead of starting over ({reread} bytes)");
}

#[tokio::test]
async fn cancel_removes_partial_files() {
    let r = rig(MemBackend::posix("a"), MemBackend::object_store("b"));
    r.a.put("big.bin", payload(1_500_000, 7));
    r.a.faults(|f| f.per_conn_bps = Some(100_000));
    let id = r.engine.submit(quiet(JobSpec::copy(vec![at("a", "big.bin")], Dest::Into(at("b", ""))))).await.unwrap();
    let e = r.engine.clone();
    wait_for(|| e.job(id).unwrap().unwrap().done_bytes > 50_000, "some progress").await;
    r.engine.cancel(id).unwrap();
    let j = r.engine.wait(id).await.unwrap();
    assert_eq!(j.state, JobState::Cancelled);
    assert!(r.b.get("big.bin").is_none());
    assert_eq!(r.b.pending_uploads(), 0, "the unfinished upload was aborted");
}

/// Starting an upload used to be the one step of a transfer without retries (XFER-24): an FTP server
/// that was out of data ports for a moment made the file fail.
#[tokio::test]
async fn regression_an_upload_that_cannot_start_at_once_is_retried() {
    let r = rig(MemBackend::posix("a"), MemBackend::posix("b"));
    tree(&r.a, "src", 1, 500);
    r.b.faults(|f| f.fail_begins = 2);
    let id = r.engine.submit(quiet(JobSpec::copy(vec![at("a", "src")], Dest::Into(at("b", ""))))).await.unwrap();
    let j = r.engine.wait(id).await.unwrap();
    assert_eq!((j.state, j.failed_items), (JobState::Done, 0));
}

/// The same for reading a file back to verify it: a good copy was reported as failed.
#[tokio::test]
async fn regression_a_check_that_cannot_read_at_once_is_repeated() {
    let r = rig(MemBackend::posix("a"), MemBackend::posix("b"));
    tree(&r.a, "src", 1, 5000);
    r.b.faults(|f| f.fail_read_after = Some((100, 2)));
    let spec = quiet(JobSpec::copy(vec![at("a", "src")], Dest::Into(at("b", ""))));
    let id = r.engine.submit(spec.with(|o| o.verify = VerifyMode::ReadBack)).await.unwrap();
    let j = r.engine.wait(id).await.unwrap();
    assert_eq!((j.state, j.failed_items), (JobState::Done, 0));
}

#[tokio::test]
async fn failed_items_can_be_retried() {
    let r = rig(MemBackend::posix("a"), MemBackend::posix("b"));
    tree(&r.a, "src", 10, 500);
    r.b.faults(|f| {
        f.fail_writes = 3;
        f.kind = Some(ErrorKind::PermissionDenied);
    });
    let id = r.engine.submit(quiet(JobSpec::copy(vec![at("a", "src")], Dest::Into(at("b", ""))))).await.unwrap();
    let j = r.engine.wait(id).await.unwrap();
    assert_eq!(j.state, JobState::PartlyFailed);
    assert_eq!(j.failed_items, 3);
    assert_eq!(r.engine.failed_items(id, 10).unwrap().len(), 3);
    r.engine.retry(id).unwrap();
    let j = r.engine.wait(id).await.unwrap();
    assert_eq!((j.state, j.failed_items), (JobState::Done, 0));
    for (p, data) in r.a.tree() {
        assert_eq!(r.b.get(&p).as_ref(), Some(&data));
    }
}

#[tokio::test]
async fn deletes_trees() {
    for b in [MemBackend::posix("a"), MemBackend::object_store("a")] {
        let r = rig(b, MemBackend::posix("b"));
        tree(&r.a, "gone", 30, 10);
        r.a.put("kept/x", "x");
        let id = r.engine.submit(quiet(JobSpec::delete(vec![at("a", "gone")]))).await.unwrap();
        let j = r.engine.wait(id).await.unwrap();
        assert_eq!(j.state, JobState::Done, "{:?}", j.error);
        assert_eq!(r.a.paths(), vec!["kept/x".to_string()]);
        assert!(r.a.arc().stat(&vp("gone")).await.is_err());
    }
    // Object stores take batches.
    let r = rig(MemBackend::object_store("a"), MemBackend::posix("b"));
    tree(&r.a, "gone", 300, 1);
    let id = r.engine.submit(quiet(JobSpec::delete(vec![at("a", "gone")]))).await.unwrap();
    r.engine.wait(id).await.unwrap();
    assert!(r.a.paths().is_empty());
    assert!(r.a.counters().delete_calls.load(Ordering::Relaxed) < 20, "deletes were batched");
}

#[tokio::test]
async fn refuses_dangerous_requests() {
    let r = rig(MemBackend::posix("a"), MemBackend::posix("b"));
    r.a.put("d/x", "x");
    assert!(r.engine.submit(JobSpec::delete(vec![at("a", "")])).await.is_err());
    // REN-9.
    let id = r.engine.submit(quiet(JobSpec::mv(vec![at("a", "d")], Dest::Into(at("a", "d/sub"))))).await.unwrap();
    let j = r.engine.wait(id).await.unwrap();
    assert_eq!(j.state, JobState::Failed);
    assert!(j.error.unwrap().contains("into itself"));
    assert_eq!(r.a.get("d/x").unwrap(), "x");
}

#[tokio::test]
async fn rename_on_a_filesystem_is_one_native_call() {
    let r = rig(MemBackend::posix("a"), MemBackend::posix("b"));
    tree(&r.a, "old", 50, 100);
    let before = r.a.tree();
    let id = r.engine.submit(quiet(JobSpec::mv(vec![at("a", "old")], Dest::Exact(at("a", "new"))))).await.unwrap();
    let j = r.engine.wait(id).await.unwrap();
    assert_eq!(j.state, JobState::Done, "{:?}", j.error);
    assert_eq!(j.move_method, Some(MoveMethod::NativeRename));
    assert_eq!(j.total_items, 1);
    assert_eq!(r.a.counters().renames.load(Ordering::Relaxed), 1);
    assert_eq!(r.a.counters().bytes_read.load(Ordering::Relaxed), 0);
    for (p, data) in before {
        assert_eq!(r.a.get(&p.replacen("old", "new", 1)).unwrap(), data);
        assert!(r.a.get(&p).is_none());
    }
}

#[tokio::test]
async fn folder_rename_on_storj_moves_each_object_without_data() {
    let r = rig(MemBackend::storj_like("a"), MemBackend::posix("b"));
    tree(&r.a, "old", 60, 200);
    r.a.arc().mkdir(&vp("old/empty")).await.unwrap();
    let before = r.a.tree();
    let id = r.engine.submit(quiet(JobSpec::mv(vec![at("a", "old")], Dest::Exact(at("a", "new"))))).await.unwrap();
    let j = r.engine.wait(id).await.unwrap();
    assert_eq!(j.state, JobState::Done, "{:?}", j.error);
    assert_eq!(j.move_method, Some(MoveMethod::PerObjectMove));
    let c = r.a.counters();
    assert_eq!(c.renames.load(Ordering::Relaxed), 60, "one server-side move per object");
    assert_eq!(c.bytes_read.load(Ordering::Relaxed) + c.bytes_written.load(Ordering::Relaxed), 0);
    assert_eq!(c.copies.load(Ordering::Relaxed), 0);
    for (p, data) in &before {
        assert_eq!(r.a.get(&p.replacen("old", "new", 1)).as_ref(), Some(data), "{p}");
    }
    assert!(r.a.paths().iter().all(|p| p.starts_with("new/")), "{:?}", r.a.paths());
    let a = r.a.arc();
    assert!(a.stat(&vp("new/empty")).await.unwrap().is_dir(), "empty folders survive");
    assert!(a.stat(&vp("old")).await.is_err());
}

#[tokio::test]
async fn folder_rename_on_s3_copies_verifies_then_deletes() {
    let r = rig(MemBackend::object_store("a"), MemBackend::posix("b"));
    tree(&r.a, "old", 40, 200);
    let before = r.a.tree();
    let id = r.engine.submit(quiet(JobSpec::mv(vec![at("a", "old")], Dest::Exact(at("a", "new"))))).await.unwrap();
    let j = r.engine.wait(id).await.unwrap();
    assert_eq!(j.state, JobState::Done, "{:?}", j.error);
    assert_eq!(j.move_method, Some(MoveMethod::ServerCopyDelete));
    let c = r.a.counters();
    assert_eq!(c.copies.load(Ordering::Relaxed), 40);
    assert_eq!(c.bytes_read.load(Ordering::Relaxed), 0, "no data passed through the client");
    // Besides the copy and the delete: one look at the destination name and one at the
    // source just before it is deleted. The copy call itself reports the finished copy.
    let stats = c.stats.load(Ordering::Relaxed);
    assert!(stats <= 40 * 2 + 10, "{stats} stat calls for 40 objects");
    for (p, data) in &before {
        assert_eq!(r.a.get(&p.replacen("old", "new", 1)).as_ref(), Some(data));
    }
    assert_eq!(r.a.paths().len(), 40);
    let items = r.engine.items(id, 0, 1000).unwrap();
    assert!(items.iter().filter(|i| i.op == Op::MoveObject).all(|i| i.move_step == Some(MoveStep::Done)));
}

#[tokio::test]
async fn move_between_backends_transfers_verifies_and_deletes() {
    let r = rig(MemBackend::posix("a"), MemBackend::object_store("b"));
    tree(&r.a, "stuff", 20, 5000);
    r.a.put("stuff/big.bin", payload(400_000, 3));
    let before = r.a.tree();
    let id = r.engine.submit(quiet(JobSpec::mv(vec![at("a", "stuff")], Dest::Into(at("b", "in"))))).await.unwrap();
    let j = r.engine.wait(id).await.unwrap();
    assert_eq!(j.state, JobState::Done, "{:?}", j.error);
    assert_eq!(j.move_method, Some(MoveMethod::TransferDelete));
    for (p, data) in &before {
        assert_eq!(r.b.get(&format!("in/{p}")).as_ref(), Some(data));
    }
    assert!(r.a.paths().is_empty(), "sources deleted: {:?}", r.a.paths());
    assert!(r.a.arc().stat(&vp("stuff")).await.is_err(), "emptied folders removed");
}

#[tokio::test]
async fn a_source_that_cannot_be_deleted_is_never_lost() {
    let r = rig(MemBackend::object_store("a"), MemBackend::posix("b"));
    tree(&r.a, "old", 6, 100);
    r.a.faults(|f| {
        f.fail_deletes = 2;
        f.kind = Some(ErrorKind::PermissionDenied);
    });
    let before = r.a.tree();
    let id = r.engine.submit(quiet(JobSpec::mv(vec![at("a", "old")], Dest::Exact(at("a", "new"))))).await.unwrap();
    let j = r.engine.wait(id).await.unwrap();
    assert_eq!(j.state, JobState::PartlyFailed);
    // Every object exists at the old or the new name, with its content.
    for (p, data) in &before {
        let new = r.a.get(&p.replacen("old", "new", 1));
        let old = r.a.get(p);
        assert!(new.as_ref() == Some(data) || old.as_ref() == Some(data), "{p}");
    }
    let failed = r.engine.failed_items(id, 10).unwrap();
    assert!(failed.iter().all(|i| i.error.as_ref().unwrap().contains("could not be deleted")));
    // Retrying finishes the job without copying again.
    let copies = r.a.counters().copies.load(Ordering::Relaxed);
    r.engine.retry(id).unwrap();
    let j = r.engine.wait(id).await.unwrap();
    assert_eq!(j.state, JobState::Done, "{:?}", j.error);
    assert_eq!(r.a.counters().copies.load(Ordering::Relaxed), copies);
    assert!(r.a.paths().iter().all(|p| p.starts_with("new/")));
}

#[tokio::test]
async fn move_asks_before_replacing_an_existing_object() {
    // REN-6: Storj's move would silently replace the target.
    let r = rig(MemBackend::storj_like("a"), MemBackend::posix("b"));
    r.a.put("one.txt", "one");
    r.a.put("two.txt", "two");
    let id = r.engine.submit(JobSpec::mv(vec![at("a", "one.txt")], Dest::Exact(at("a", "two.txt")))).await.unwrap();
    let e = r.engine.clone();
    wait_for(|| !e.pending_questions().is_empty(), "a question").await;
    assert_eq!(r.a.get("two.txt").unwrap(), "two", "nothing replaced before the answer");
    let q = r.engine.pending_questions().remove(0);
    r.engine.answer(q.id, Answer { choice: Choice::Skip, apply_to_all: false }).unwrap();
    let j = r.engine.wait(id).await.unwrap();
    assert_eq!((j.state, j.skipped_items), (JobState::Done, 1));
    assert_eq!(r.a.get("one.txt").unwrap(), "one");
    assert_eq!(r.a.get("two.txt").unwrap(), "two");
}

#[tokio::test]
async fn a_source_changed_during_the_move_keeps_both() {
    let r = rig(MemBackend::posix("a"), MemBackend::posix("b"));
    r.a.put("doc.bin", payload(900_000, 1));
    r.a.faults(|f| f.per_conn_bps = Some(150_000));
    let id = r.engine.submit(quiet(JobSpec::mv(vec![at("a", "doc.bin")], Dest::Into(at("b", ""))))).await.unwrap();
    let e = r.engine.clone();
    wait_for(|| e.job(id).unwrap().unwrap().done_bytes > 50_000, "some progress").await;
    let edited = payload(900_000, 2);
    r.a.put("doc.bin", edited.clone());
    r.a.faults(|f| f.per_conn_bps = None);
    let j = r.engine.wait(id).await.unwrap();
    assert_eq!(j.state, JobState::Failed);
    assert!(j.error.unwrap().contains("changed"));
    assert_eq!(r.a.get("doc.bin").unwrap(), edited, "the edited original is still there");
}

#[tokio::test]
async fn large_emulated_moves_need_confirmation() {
    let s = EngineSettings { confirm_emulated_over: 10, ..settings() };
    // Without a terminal: stopped by the guard (CLI exit code 4), nothing moved.
    let r = rig_with(MemBackend::object_store("a"), MemBackend::posix("b"), s.clone());
    tree(&r.a, "old", 20, 10);
    let id = r.engine.submit(quiet(JobSpec::mv(vec![at("a", "old")], Dest::Exact(at("a", "new"))))).await.unwrap();
    let j = r.engine.wait(id).await.unwrap();
    assert_eq!(j.state, JobState::Failed);
    assert!(j.error.unwrap().starts_with(GUARD_PREFIX));
    assert!(r.a.paths().iter().all(|p| p.starts_with("old/")));
    // --yes.
    let spec = quiet(JobSpec::mv(vec![at("a", "old")], Dest::Exact(at("a", "new")))).with(|o| o.assume_yes = true);
    let id = r.engine.submit(spec).await.unwrap();
    assert_eq!(r.engine.wait(id).await.unwrap().state, JobState::Done);
    // Interactive: the question says what will happen (REN-10).
    let r = rig_with(MemBackend::object_store("a"), MemBackend::posix("b"), s);
    tree(&r.a, "old", 20, 10);
    let id = r.engine.submit(JobSpec::mv(vec![at("a", "old")], Dest::Exact(at("a", "new")))).await.unwrap();
    let e = r.engine.clone();
    wait_for(|| !e.pending_questions().is_empty(), "a question").await;
    let q = r.engine.pending_questions().remove(0);
    match &q.kind {
        QuestionKind::ConfirmEmulated { objects, method, transfers_data, .. } => {
            assert_eq!((*objects, *method, *transfers_data), (20, MoveMethod::ServerCopyDelete, false));
        }
        other => panic!("{other:?}"),
    }
    r.engine.answer(q.id, Answer { choice: Choice::Cancel, apply_to_all: false }).unwrap();
    assert_eq!(r.engine.wait(id).await.unwrap().state, JobState::Cancelled);
    assert!(r.a.paths().iter().all(|p| p.starts_with("old/")));
}

#[tokio::test]
async fn locked_sources_offer_copy_instead() {
    let r = rig(MemBackend::object_store("a"), MemBackend::posix("b"));
    r.a.put("held.bin", "data");
    r.a.lock_object("held.bin");
    let id = r.engine.submit(JobSpec::mv(vec![at("a", "held.bin")], Dest::Exact(at("a", "copy.bin")))).await.unwrap();
    let e = r.engine.clone();
    wait_for(|| !e.pending_questions().is_empty(), "a question").await;
    let q = r.engine.pending_questions().remove(0);
    assert!(matches!(q.kind, QuestionKind::DeleteBlocked { .. }));
    r.engine.answer(q.id, Answer { choice: Choice::CopyInstead, apply_to_all: false }).unwrap();
    let j = r.engine.wait(id).await.unwrap();
    assert_eq!((j.state, j.kind), (JobState::Done, JobKind::Copy));
    assert_eq!(r.a.get("held.bin").unwrap(), "data");
    assert_eq!(r.a.get("copy.bin").unwrap(), "data");
}

#[tokio::test]
async fn not_enough_space_stops_before_starting() {
    let r = rig(MemBackend::posix("a"), MemBackend::posix("b"));
    let dir = tempfile::tempdir().unwrap();
    r.a.put("huge.bin", "x");
    // Pretend the file is larger than any disk by journaling a batch with a declared size.
    let to = Location::parse(dir.path().join("huge.bin").to_str().unwrap()).unwrap();
    let spec =
        quiet(JobSpec::batch("big", vec![(1, Action::Copy { from: at("a", "huge.bin"), to, size: u64::MAX / 4 })]));
    let id = r.engine.submit(spec).await.unwrap();
    let j = r.engine.wait(id).await.unwrap();
    assert_eq!(j.state, JobState::Failed);
    assert!(j.error.unwrap().contains("not enough free space"));
    assert_eq!(r.a.counters().bytes_read.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn batch_runs_phases_in_order() {
    let r = rig(MemBackend::posix("a"), MemBackend::posix("b"));
    r.a.put("x.txt", "x");
    r.a.put("y.txt", "y");
    r.b.put("stale/old.txt", "old");
    r.b.put("was.txt", "moved");
    let actions = vec![
        (0, Action::Mkdir(at("b", "sub"))),
        (1, Action::Move { from: at("b", "was.txt"), to: at("b", "sub/now.txt"), size: 5 }),
        (2, Action::Copy { from: at("a", "x.txt"), to: at("b", "sub/x.txt"), size: 1 }),
        (2, Action::Copy { from: at("a", "y.txt"), to: at("b", "y.txt"), size: 1 }),
        (3, Action::Delete { at: at("b", "stale/old.txt"), is_dir: false }),
        (4, Action::Delete { at: at("b", "stale"), is_dir: true }),
    ];
    let id = r.engine.submit(quiet(JobSpec::batch("Sync", actions))).await.unwrap();
    let j = r.engine.wait(id).await.unwrap();
    assert_eq!(j.state, JobState::Done, "{:?}", j.error);
    assert_eq!(j.total_items, 6);
    assert!(j.spec.actions.is_empty(), "the stored description stays small");
    assert_eq!(r.b.paths(), vec!["sub/now.txt", "sub/x.txt", "y.txt"]);
}

#[tokio::test]
async fn queue_order_and_limits() {
    let s = EngineSettings { max_active_jobs: 1, ..settings() };
    let r = rig_with(MemBackend::posix("a"), MemBackend::posix("b"), s);
    for n in ["one", "two", "three"] {
        r.a.put(&format!("{n}.bin"), payload(200_000, 1));
    }
    r.a.faults(|f| f.per_conn_bps = Some(400_000));
    let mut ids = vec![];
    for n in ["one", "two", "three"] {
        let spec = quiet(JobSpec::copy(vec![at("a", &format!("{n}.bin"))], Dest::Into(at("b", ""))));
        ids.push(r.engine.submit(spec).await.unwrap());
    }
    // Move the last job ahead of the second while the first runs (UI-7).
    r.engine.reorder(ids[2], Some(ids[1])).unwrap();
    r.engine.set_job_limit(ids[1], 5_000_000).unwrap();
    let order: Vec<JobId> = r.engine.jobs().unwrap().iter().map(|j| j.id).collect();
    assert_eq!(order, vec![ids[0], ids[2], ids[1]]);
    for id in &ids {
        assert_eq!(r.engine.wait(*id).await.unwrap().state, JobState::Done);
    }
    let fin = |id: JobId| r.engine.job(id).unwrap().unwrap().finished_ms.unwrap();
    assert!(fin(ids[2]) <= fin(ids[1]), "the reordered job ran first");
    assert_eq!(r.engine.clear_finished().unwrap(), 3);
    assert!(r.engine.jobs().unwrap().is_empty());
}

/// Run `f` on its own runtime, then drop the runtime without letting anything
/// finish: the closest thing to a crash that a test can do.
fn crash_after<T: Send + 'static>(f: impl std::future::Future<Output = T> + Send + 'static) -> T {
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let out = rt.block_on(f);
    // Returns once the workers have stopped; otherwise the crashed engine would go on for a while.
    rt.shutdown_timeout(Duration::from_secs(10));
    out
}

#[test]
fn transfer_continues_after_a_crash() {
    let (a, b) = (MemBackend::posix("a"), MemBackend::posix("b"));
    let data = payload(2_000_000, 5);
    a.put("big.bin", data.clone());
    a.put("small.txt", "hello");
    a.faults(|f| f.per_conn_bps = Some(150_000));
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("journal.sqlite");
    let (a2, b2, j2) = (a.clone(), b.clone(), journal.clone());
    let id = crash_after(async move {
        let engine = open(&j2, &a2, &b2, settings());
        let spec = quiet(JobSpec::copy(vec![at("a", "big.bin"), at("a", "small.txt")], Dest::Into(at("b", ""))));
        let id = engine.submit(spec).await.unwrap();
        let e = engine.clone();
        // Wait until a checkpoint has reached the journal.
        wait_for(
            || e.items(id, 0, 10).unwrap().iter().any(|i| i.bytes_done > 200_000 && i.state == ItemState::Running),
            "a checkpoint",
        )
        .await;
        id
    });
    assert!(b.get("big.bin").is_none());
    a.faults(|f| f.per_conn_bps = None);
    let before = a.counters().bytes_read.load(Ordering::Relaxed);
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    rt.block_on(async {
        let engine = open(&journal, &a, &b, settings());
        let j = engine.wait(id).await.unwrap();
        assert_eq!(j.state, JobState::Done, "{:?}", j.error);
        engine.shutdown().await;
    });
    assert_eq!(b.get("big.bin").unwrap(), data);
    assert_eq!(b.get("small.txt").unwrap(), "hello");
    let reread = a.counters().bytes_read.load(Ordering::Relaxed) - before;
    assert!(reread < data.len() as u64 - 150_000, "continued from the checkpoint, re-read {reread} bytes");
}

fn interrupted_move(
    a: MemBackend,
) -> (MemBackend, MemBackend, tempfile::TempDir, JobId, std::collections::BTreeMap<String, bytes::Bytes>) {
    let b = MemBackend::posix("b");
    tree(&a, "old", 60, 300);
    let before = a.tree();
    a.faults(|f| f.latency = Some(Duration::from_millis(4)));
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("journal.sqlite");
    let (a2, b2) = (a.clone(), b.clone());
    let id = crash_after(async move {
        let engine = open(&journal, &a2, &b2, settings());
        let spec = quiet(JobSpec::mv(vec![at("a", "old")], Dest::Exact(at("a", "new"))));
        let id = engine.submit(spec).await.unwrap();
        let e = engine.clone();
        wait_for(|| e.job(id).unwrap().unwrap().done_items >= 15, "part of the move").await;
        id
    });
    a.faults(|f| f.latency = None);
    let moved = a.paths().iter().filter(|p| p.starts_with("new/")).count();
    assert!((15..60).contains(&moved), "the crash left the folder half moved ({moved})");
    // Nothing was lost in the crash.
    for (p, data) in &before {
        let new = a.get(&p.replacen("old", "new", 1));
        assert!(a.get(p).as_ref() == Some(data) || new.as_ref() == Some(data), "{p}");
    }
    (a, b, dir, id, before)
}

async fn reopen_interrupted(a: &MemBackend, b: &MemBackend, dir: &tempfile::TempDir, id: JobId) -> Engine {
    let engine = open(&dir.path().join("journal.sqlite"), a, b, settings());
    let e = engine.clone();
    wait_for(|| !e.pending_questions().is_empty(), "the resume-or-roll-back question").await;
    let q = engine.pending_questions().remove(0);
    assert!(matches!(q.kind, QuestionKind::InterruptedMove { .. }), "{:?}", q.kind);
    assert_eq!(q.choices, vec![Choice::ResumeMove, Choice::RollBack, Choice::Cancel]);
    assert_eq!(engine.job(id).unwrap().unwrap().state, JobState::NeedsAttention);
    engine
}

#[test]
fn interrupted_folder_rename_can_be_resumed() {
    for a in [MemBackend::storj_like("a"), MemBackend::object_store("a")] {
        let (a, b, dir, id, before) = interrupted_move(a);
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        rt.block_on(async {
            let engine = reopen_interrupted(&a, &b, &dir, id).await;
            engine.resume(id).unwrap();
            let j = engine.wait(id).await.unwrap();
            assert_eq!(j.state, JobState::Done, "{:?}", j.error);
            engine.shutdown().await;
        });
        assert_eq!(a.paths().len(), before.len());
        for (p, data) in &before {
            assert_eq!(a.get(&p.replacen("old", "new", 1)).as_ref(), Some(data), "{p}");
        }
    }
}

#[test]
fn interrupted_folder_rename_can_be_rolled_back() {
    for a in [MemBackend::storj_like("a"), MemBackend::object_store("a")] {
        let (a, b, dir, id, before) = interrupted_move(a);
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        rt.block_on(async {
            let engine = reopen_interrupted(&a, &b, &dir, id).await;
            engine.roll_back(id).unwrap();
            let j = engine.wait(id).await.unwrap();
            assert_eq!(j.state, JobState::Cancelled);
            assert!(j.error.unwrap().contains("everything is where it was"));
            engine.shutdown().await;
        });
        assert_eq!(a.tree(), before, "exactly the original folder again");
    }
}

#[tokio::test]
async fn shutdown_keeps_work_resumable() {
    let r = rig(MemBackend::posix("a"), MemBackend::posix("b"));
    let data = payload(1_200_000, 5);
    r.a.put("big.bin", data.clone());
    r.a.faults(|f| f.per_conn_bps = Some(150_000));
    let id = r.engine.submit(quiet(JobSpec::copy(vec![at("a", "big.bin")], Dest::Into(at("b", ""))))).await.unwrap();
    let e = r.engine.clone();
    wait_for(|| e.job(id).unwrap().unwrap().done_bytes > 100_000, "some progress").await;
    r.engine.shutdown().await;
    assert!(r.b.get("big.bin").is_none());
    r.a.faults(|f| f.per_conn_bps = None);
    let engine = open(&r.journal, &r.a, &r.b, settings());
    let j = engine.wait(id).await.unwrap();
    assert_eq!(j.state, JobState::Done, "{:?}", j.error);
    assert_eq!(r.b.get("big.bin").unwrap(), data);
}

#[test]
fn locations_parse_like_rclone_and_scp() {
    let l = Location::parse("media:films/a.mkv").unwrap();
    assert_eq!((l.remote.as_str(), l.path.as_str()), ("media", "films/a.mkv"));
    assert_eq!(l.to_string(), "media:films/a.mkv");
    assert_eq!(Location::parse("media:").unwrap().path, vp(""));
    let local = Location::parse("some/file.txt").unwrap();
    assert!(local.is_local() && local.path.as_str().ends_with("some/file.txt"));
    if cfg!(windows) {
        // CLI-1: a single letter before the colon is a drive.
        let d = Location::parse(r"C:\Users\x").unwrap();
        assert!(d.is_local());
        assert_eq!(d.path.as_str(), "C:/Users/x");
        assert_eq!(d.to_string(), r"C:\Users\x");
    }
    assert!(Location::parse("media:../escape").is_err());
}

/// Two remotes on one account or disk with different start folders. The paths of one mean
/// something else in the other, and one file can have a name in both.
struct SharedDisk {
    engine: Engine,
    disk: PathBuf,
    _dir: tempfile::TempDir,
}

impl SharedDisk {
    /// `all` starts at the top, `one` in the folder `one`, `two` in the folder `two`.
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let disk = dir.path().join("disk");
        for d in ["one", "two"] {
            std::fs::create_dir_all(disk.join(d)).unwrap();
        }
        let rooted = |p: PathBuf| -> ls_vfs::DynBackend { Arc::new(ls_backends::LocalBackend::rooted(p)) };
        let r = MapResolver::new()
            .with("all", rooted(disk.clone()))
            .with("one", rooted(disk.join("one")))
            .with("two", rooted(disk.join("two")));
        let engine =
            Engine::open(Journal::open(&dir.path().join("j.sqlite")).unwrap(), Arc::new(r), settings()).unwrap();
        Self { engine, disk, _dir: dir }
    }

    async fn run(&self, spec: JobSpec) -> JobView {
        let id = self.engine.submit(quiet(spec)).await.unwrap();
        self.engine.wait(id).await.unwrap()
    }

    fn read(&self, p: &str) -> Option<String> {
        std::fs::read_to_string(self.disk.join(p)).ok()
    }
}

#[tokio::test]
async fn regression_remotes_with_different_start_folders_keep_their_paths_apart() {
    let s = SharedDisk::new();
    for (from, to, moves) in [("m.txt", "moved.txt", true), ("c.txt", "copied.txt", false)] {
        std::fs::write(s.disk.join("one").join(from), from).unwrap();
        let (src, dst) = (vec![at("one", from)], Dest::Exact(at("two", to)));
        let job = s.run(if moves { JobSpec::mv(src, dst) } else { JobSpec::copy(src, dst) }).await;
        assert_eq!(job.state, JobState::Done, "{:?}", job.error);
        assert_eq!(s.read(&format!("two/{to}")).as_deref(), Some(from), "it is where it was sent");
        assert_eq!(s.read(&format!("one/{to}")), None, "and not in the other remote");
        assert_eq!(s.read(&format!("one/{from}")).is_none(), moves);
    }
}

#[tokio::test]
async fn regression_a_file_is_never_copied_or_moved_onto_itself_under_another_name() {
    let s = SharedDisk::new();
    std::fs::write(s.disk.join("one/x.txt"), "only copy").unwrap();
    for moves in [false, true] {
        for (from, to) in [(at("one", "x.txt"), at("all", "one/x.txt")), (at("all", "one/x.txt"), at("one", "x.txt"))] {
            let mut spec = if moves {
                JobSpec::mv(vec![from], Dest::Exact(to))
            } else {
                JobSpec::copy(vec![from], Dest::Exact(to))
            };
            spec.options.conflict = ConflictPolicy::Overwrite;
            s.run(spec).await;
            assert_eq!(s.read("one/x.txt").as_deref(), Some("only copy"), "move: {moves}");
        }
        // Nor a folder into itself.
        let (src, dst) = (vec![at("all", "one")], Dest::Exact(at("one", "inner")));
        let job = s.run(if moves { JobSpec::mv(src, dst) } else { JobSpec::copy(src, dst) }).await;
        assert_eq!(job.state, JobState::Failed, "move: {moves}");
        assert_eq!(s.read("one/x.txt").as_deref(), Some("only copy"));
    }
}
