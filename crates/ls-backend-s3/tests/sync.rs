//! Syncs and folder copies with a bucket. Listings there carry the time of the
//! upload and only a look at each object the time of the file (VFS-3); taking
//! one for the other made every file look changed.

mod common;

use common::TestServer;
use ls_engine::{ConflictPolicy, Dest, Engine, EngineSettings, JobSpec, JobState, Journal, Location, MapResolver};
use ls_sync::*;
use ls_testkit::{MemBackend, vp};
use ls_vfs::{Backend, DynBackend};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

const T0: i64 = 1_600_000_000_000;

struct Rig {
    server: TestServer,
    disk: MemBackend,
    left: DynBackend,
    right: DynBackend,
    engine: Engine,
    state: StateDb,
    dir: tempfile::TempDir,
}

impl Rig {
    async fn new() -> Self {
        let server = TestServer::start(&["bkt"]).await;
        let disk = MemBackend::posix("disk");
        let left: DynBackend = disk.arc();
        let right: DynBackend = Arc::new(server.backend(Some("bkt")).await);
        let dir = tempfile::tempdir().unwrap();
        let resolver = MapResolver::new().with("disk", left.clone()).with("s3", right.clone());
        let journal = Journal::open(&dir.path().join("journal.sqlite")).unwrap();
        let engine = Engine::open(journal, Arc::new(resolver), EngineSettings::default()).unwrap();
        Rig { server, disk, left, right, engine, state: StateDb::open_in_memory().unwrap(), dir }
    }
    fn job(&self, mode: Mode) -> SyncJob {
        SyncJob::new("Test", Location::new("disk", vp("data")), Location::new("s3", vp("data")), mode)
    }
    async fn plan(&self, job: &SyncJob, state: Option<&StateDb>) -> Plan {
        let (opts, stop) = (CompareOptions::default(), CancellationToken::new());
        let (l, r) = (self.left.clone(), self.right.clone());
        plan(&compare(job, &job.pairs[0], l, r, state, &opts, no_progress(), &stop).await.unwrap(), job)
    }
    /// What a run would do: path and operation.
    async fn todo(&self, job: &SyncJob) -> Vec<(String, Operation)> {
        ops(&self.plan(job, Some(&self.state)).await)
    }
    async fn sync(&self, job: &SyncJob) {
        let p = self.plan(job, Some(&self.state)).await;
        let lock = LockOptions { state_dir: Some(self.dir.path().to_path_buf()), ..Default::default() };
        let opts = RunOptions { lock, ..Default::default() };
        let report = run(&self.engine, job, &p, Some(&self.state), &opts).await.unwrap();
        assert!(report.is_complete(), "failed: {:?}, skipped: {:?}", report.failed, report.skipped);
    }
    fn in_bucket(&self, key: &str) -> String {
        String::from_utf8(self.server.s3.object("bkt", key).unwrap().data.to_vec()).unwrap()
    }
}

fn ops(p: &Plan) -> Vec<(String, Operation)> {
    p.rows().iter().filter(|r| r.op != Operation::Nothing).map(|r| (r.path().to_string(), r.op)).collect()
}

#[tokio::test]
async fn files_uploaded_by_a_sync_are_in_step_afterwards() {
    for mode in [Mode::Update, Mode::Mirror, Mode::TwoWay] {
        let rig = Rig::new().await;
        rig.disk.put_at("data/a.txt", "a", Some(T0));
        rig.disk.put_at("data/sub/b.txt", "b", Some(T0 + 1));
        let job = rig.job(mode);
        rig.sync(&job).await;
        assert_eq!(rig.todo(&job).await, [], "{mode:?}: nothing is left to do");
        // Nor without the memory of the last run, for example on another computer.
        assert_eq!(ops(&rig.plan(&job, None).await), [], "{mode:?}: by the times alone");

        rig.disk.put_at("data/a.txt", "edited", Some(T0 + 60_000));
        assert_eq!(rig.todo(&job).await, [("a.txt".to_string(), Operation::UpdateRight)], "{mode:?}");
        rig.sync(&job).await;
        assert_eq!(rig.in_bucket("data/a.txt"), "edited");
        assert_eq!(rig.todo(&job).await, [], "{mode:?}");
    }
}

#[tokio::test]
async fn changes_made_in_the_bucket_come_back_in_a_two_way_sync() {
    let rig = Rig::new().await;
    for name in ["a", "b", "c"] {
        rig.disk.put_at(&format!("data/{name}.txt"), name, Some(T0));
    }
    let job = rig.job(Mode::TwoWay);
    rig.sync(&job).await;
    // Written by another program, deleted, and renamed inside the bucket.
    rig.server.s3.seed("bkt", "data/a.txt", "from elsewhere");
    let b = rig.server.backend(Some("bkt")).await;
    b.delete(&[ls_vfs::DeleteItem::file(vp("data/b.txt"))]).await.remove(0).unwrap();
    rig.sync(&job).await;
    assert_eq!(rig.disk.get("data/a.txt").unwrap(), "from elsewhere");
    assert_eq!(rig.disk.get("data/b.txt"), None);
    assert_eq!(rig.disk.get("data/c.txt").unwrap(), "c");
    assert_eq!(rig.todo(&job).await, []);
}

#[tokio::test]
async fn a_folder_copied_from_a_bucket_keeps_the_times_of_its_files() {
    let rig = Rig::new().await;
    rig.disk.put_at("data/a.txt", "a", Some(T0));
    rig.sync(&rig.job(Mode::Update)).await;
    let spec = JobSpec::copy(vec![Location::new("s3", vp("data"))], Dest::Into(Location::new("disk", vp("back"))));
    let id = rig.engine.submit(spec.clone()).await.unwrap();
    assert_eq!(rig.engine.wait(id).await.unwrap().state, JobState::Done);
    assert_eq!(rig.left.stat(&vp("back/data/a.txt")).await.unwrap().mtime_ms, Some(T0));
    // "Only if newer" goes by that time too: the upload is later than this file, the original is not.
    rig.disk.put_at("back/data/a.txt", "mine", Some(T0 + 10_000));
    let mut newer = spec;
    newer.options.conflict = ConflictPolicy::OverwriteIfNewer;
    let id = rig.engine.submit(newer).await.unwrap();
    rig.engine.wait(id).await.unwrap();
    assert_eq!(rig.disk.get("back/data/a.txt").unwrap(), "mine");
}
