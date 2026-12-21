//! Crash tests at every journal transition (spec §12.2; SAFE-1, SAFE-2, REN-2..4).
//!
//! A "process" here is one Tokio runtime with one engine. It is killed by
//! throwing a switch that every backend call and every journal write checks:
//! from that instant nothing more reaches the journal or the backends, and the
//! runtime is dropped without a shutdown. A new journal handle and a new
//! engine then recover, exactly as after a real kill.
//!
//! For each scenario a first run counts the journal writes and the mutating
//! backend calls. The scenario is then repeated once per write and per call,
//! crashing just before it and just after it. "Before a journal write" is the
//! crash between an action and its journal entry; "after a backend call" is
//! the crash between an action and anything learning that it happened.
//!
//! After every crash and after every recovery these must hold:
//!  * nothing is lost: each file is whole at its source or whole at its destination;
//!  * no source is gone unless its complete copy is at the destination;
//!  * no partial data sits under a final name;
//!  * no names appear that the job did not plan (temp files excepted, while unfinished);
//!  * the job ends Done, or rolled back with everything where it was;
//!  * recovering twice changes nothing more than recovering once.
//!
//! Default run: small trees, every point. Long run with a bigger folder:
//! `cargo test -p ls-engine --test crash -- --ignored`

use bytes::Bytes;
use ls_backends::LocalBackend;
use ls_engine::*;
use ls_testkit::gate::{Gate, GateOp, GateVerdict};
use ls_testkit::{MemBackend, payload, vp};
use ls_vfs::DynBackend;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn settings() -> EngineSettings {
    EngineSettings {
        segment_threshold: 64 * 1024,
        min_split: 16 * 1024,
        retry_base_delay: Duration::from_millis(1),
        retries: 1,
        ..Default::default()
    }
}

/// Where files live: an in-memory backend or a real folder.
#[derive(Clone)]
enum Store {
    Mem(MemBackend),
    Local(PathBuf),
}

fn walk(root: &Path, dir: &Path, files: &mut BTreeMap<String, Bytes>, dirs: &mut BTreeSet<String>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        let rel = p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
        if p.is_dir() {
            dirs.insert(rel);
            walk(root, &p, files, dirs);
        } else {
            files.insert(rel, Bytes::from(std::fs::read(&p).unwrap()));
        }
    }
}

impl Store {
    fn backend(&self) -> DynBackend {
        match self {
            Store::Mem(m) => m.arc(),
            Store::Local(root) => Arc::new(LocalBackend::rooted(root.clone())),
        }
    }
    /// Every file, temp files included.
    fn tree(&self) -> BTreeMap<String, Bytes> {
        match self {
            Store::Mem(m) => m.tree(),
            Store::Local(root) => {
                let (mut f, mut d) = (BTreeMap::new(), BTreeSet::new());
                walk(root, root, &mut f, &mut d);
                f
            }
        }
    }
    fn has_dir(&self, path: &str) -> bool {
        match self {
            Store::Mem(m) => m.exists(path) && m.get(path).is_none(),
            Store::Local(root) => root.join(path).is_dir(),
        }
    }
    fn unfinished_uploads(&self) -> usize {
        match self {
            Store::Mem(m) => m.pending_uploads(),
            Store::Local(_) => 0,
        }
    }
    fn put(&self, path: &str, data: Bytes) {
        match self {
            Store::Mem(m) => m.put(path, data),
            Store::Local(root) => {
                let p = root.join(path);
                std::fs::create_dir_all(p.parent().unwrap()).unwrap();
                std::fs::write(p, &data).unwrap();
            }
        }
    }
}

fn is_temp(name: &str) -> bool {
    name.ends_with(".lspart")
}

struct File {
    src: String,
    dst: String,
    data: Bytes,
}

struct World {
    a: Store,
    b: Store,
    ga: Gate,
    gb: Gate,
    switch: Arc<AtomicBool>,
    dir: tempfile::TempDir,
    files: Vec<File>,
    /// Destination paths are on `a` (a rename inside one backend).
    dst_on_a: bool,
    mv: bool,
    /// Source folders that a finished move must have removed.
    src_dirs: Vec<String>,
    spec: JobSpec,
    initial_a: BTreeMap<String, Bytes>,
    initial_b: BTreeMap<String, Bytes>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Posix,
    S3,
    Storj,
    Local,
}

fn store(kind: Kind, id: &str, dir: &Path) -> Store {
    match kind {
        Kind::Posix => Store::Mem(MemBackend::posix(id)),
        // Small parts, so that the bigger test files really are multipart uploads.
        Kind::S3 => {
            let m = MemBackend::object_store(id);
            m.set_part_size(16 * 1024);
            Store::Mem(m)
        }
        Kind::Storj => {
            let m = MemBackend::storj_like(id);
            m.set_part_size(16 * 1024);
            Store::Mem(m)
        }
        Kind::Local => {
            let root = dir.join(format!("root-{id}"));
            std::fs::create_dir_all(&root).unwrap();
            Store::Local(root)
        }
    }
}

fn at(remote: &str, path: &str) -> Location {
    Location::new(remote, vp(path))
}

/// `files`: (path below the source folder, size). Sources live under `src/` on `a`.
fn world(ka: Kind, kb: Kind, files: &[(&str, usize)], mv: bool, same_backend: bool) -> World {
    let dir = tempfile::tempdir().unwrap();
    let a = store(ka, "a", dir.path());
    let b = store(kb, "b", dir.path());
    let mut list = Vec::new();
    let mut src_dirs = BTreeSet::new();
    for (i, (rel, size)) in files.iter().enumerate() {
        let data = payload(*size, 7 + i as u64);
        a.put(&format!("src/{rel}"), data.clone());
        list.push(File { src: format!("src/{rel}"), dst: format!("out/{rel}"), data });
        let mut d = format!("src/{rel}");
        while let Some(i) = d.rfind('/') {
            d.truncate(i);
            src_dirs.insert(d.clone());
        }
    }
    let to = if same_backend { at("a", "out") } else { at("b", "out") };
    let mut spec = if mv {
        JobSpec::mv(vec![at("a", "src")], Dest::Exact(to))
    } else {
        JobSpec::copy(vec![at("a", "src")], Dest::Exact(to))
    };
    spec.options.non_interactive = true;
    spec.options.assume_yes = true;
    let switch = Arc::new(AtomicBool::new(false));
    let ga = Gate::new(a.backend(), switch.clone());
    let gb = Gate::new(b.backend(), switch.clone());
    let (initial_a, initial_b) = (a.tree(), b.tree());
    World {
        a,
        b,
        ga,
        gb,
        switch,
        dir,
        files: list,
        dst_on_a: same_backend,
        mv,
        src_dirs: if mv { src_dirs.into_iter().collect() } else { vec![] },
        spec,
        initial_a,
        initial_b,
    }
}

/// The SAFE / REN invariants that must hold at every moment.
fn check_safe(w: &World, when: &str) {
    let (ta, tb) = (w.a.tree(), w.b.tree());
    let td = if w.dst_on_a { &ta } else { &tb };
    for f in &w.files {
        let (s, d) = (ta.get(&f.src), td.get(&f.dst));
        if let Some(d) = d {
            assert!(
                d == &f.data,
                "{when}: {} is under its final name but is not the whole file ({} of {} bytes, or wrong content)",
                f.dst,
                d.len(),
                f.data.len()
            );
        }
        if let Some(s) = s {
            assert!(s == &f.data, "{when}: source {} was modified", f.src);
        }
        if w.mv {
            assert!(s.is_some() || d.is_some(), "{when}: {} is at neither its old nor its new place: lost", f.src);
        } else {
            assert!(s.is_some(), "{when}: a copy removed its source {}", f.src);
        }
    }
    let src: BTreeSet<&str> = w.files.iter().map(|f| f.src.as_str()).collect();
    let dst: BTreeSet<&str> = w.files.iter().map(|f| f.dst.as_str()).collect();
    for k in ta.keys() {
        let known = src.contains(k.as_str()) || (w.dst_on_a && (dst.contains(k.as_str()) || is_temp(k)));
        assert!(known, "{when}: unexpected name on the source side: {k}");
    }
    for k in tb.keys() {
        let known = !w.dst_on_a && (dst.contains(k.as_str()) || is_temp(k));
        assert!(known, "{when}: unexpected name on the destination side: {k}");
    }
}

/// Temp files and unfinished uploads that nothing will ever finish or remove.
///
/// The engine journals a writer right after creating it, so the only way to
/// orphan one is to die between those two steps (or, when rolling back a
/// move between backends, anywhere in the transfer back, which is not
/// journaled). `lives` are the lives that crashed; each may leave at most as
/// many orphans per side as it created writers without journaling them.
fn check_leftovers(w: &World, lives: &[&Life], when: &str) {
    let allowed_a: usize = lives.iter().map(|l| l.unjournaled_writers(true, w.dst_on_a)).sum();
    let allowed_b: usize = lives.iter().map(|l| l.unjournaled_writers(false, w.dst_on_a)).sum();
    for (side, s, allowed) in [("source", &w.a, allowed_a), ("destination", &w.b, allowed_b)] {
        let temps: Vec<String> = s.tree().into_keys().filter(|k| is_temp(k)).collect();
        let n = temps.len() + s.unfinished_uploads();
        assert!(
            n <= allowed,
            "{when}: {n} temp files / unfinished uploads left on the {side} side, at most {allowed} can be explained \
             by a crash between creating a writer and journaling it: {temps:?}"
        );
    }
}

/// The job finished: everything is at the destination (and, for a move, only there).
fn check_complete(w: &World, lives: &[&Life], when: &str) {
    check_safe(w, when);
    let (ta, tb) = (w.a.tree(), w.b.tree());
    let td = if w.dst_on_a { &ta } else { &tb };
    for f in &w.files {
        assert!(td.get(&f.dst) == Some(&f.data), "{when}: {} is missing at the destination", f.dst);
        if w.mv {
            assert!(!ta.contains_key(&f.src), "{when}: the job is done but {} is still at the source", f.src);
        }
    }
    for d in &w.src_dirs {
        assert!(!w.a.has_dir(d), "{when}: the moved folder {d} still exists at the source");
    }
    check_leftovers(w, lives, when);
}

/// Rolled back, or never started: exactly the original state.
fn check_untouched(w: &World, lives: &[&Life], when: &str) {
    check_safe(w, when);
    let real = |s: &Store| -> BTreeMap<String, Bytes> { s.tree().into_iter().filter(|(k, _)| !is_temp(k)).collect() };
    assert!(real(&w.a) == w.initial_a, "{when}: the source side is not what it was: {:?}", w.a.tree().keys());
    assert!(real(&w.b) == w.initial_b, "{when}: the destination side is not what it was: {:?}", w.b.tree().keys());
    check_leftovers(w, lives, when);
}

/// Where a life of the process ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum At {
    Never,
    /// At the n-th journal write whose name starts with the prefix; `true` = just after it.
    Journal(&'static str, u64, bool),
    /// At the n-th mutating call on the source / destination backend.
    Src(u64, bool),
    Dst(u64, bool),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OnQuestion {
    Resume,
    RollBack,
}

#[derive(Debug, Default, Clone)]
struct Life {
    id: Option<JobId>,
    /// The journal write or backend call the crash fell on.
    crashed_at: Option<String>,
    journal_writes: Vec<String>,
    src_calls: Vec<GateOp>,
    dst_calls: Vec<GateOp>,
    state: Option<JobState>,
    error: Option<String>,
    asked: bool,
    /// Journal writes named `checkpoint` that reached the journal.
    checkpoints: usize,
}

impl Life {
    /// Writers this life created on one side and never got into the journal.
    fn unjournaled_writers(&self, src_side: bool, dst_on_a: bool) -> usize {
        if self.crashed_at.is_none() {
            return 0;
        }
        let begun = |calls: &[GateOp]| calls.iter().filter(|c| **c == GateOp::BeginWrite).count();
        // Checkpoints are journaled for writers on the job's destination only.
        let dst_is_this_side = src_side == dst_on_a;
        let n = begun(if src_side { &self.src_calls } else { &self.dst_calls });
        // A move between backends that is rolled back writes on the source side too, unjournaled.
        if dst_is_this_side { n.saturating_sub(self.checkpoints) } else { n }
    }
}

/// Everything in the journal that recovery can change.
fn journal_image(j: &Journal) -> Vec<String> {
    let mut out = Vec::new();
    for job in j.jobs().unwrap() {
        out.push(format!("job {} {:?} {:?}", job.id, job.state, job.error));
        for it in j.items(job.id, 0, 100_000).unwrap() {
            out.push(format!(
                "item {} {:?} {:?} step={:?} done={} attempts={} resume={}",
                it.view.id,
                it.view.op,
                it.view.state,
                it.view.move_step,
                it.view.bytes_done,
                it.attempts,
                it.resume.is_some()
            ));
        }
    }
    out
}

fn gate_hook(g: &Gate, at: Option<(u64, bool)>, log: Arc<Mutex<Vec<GateOp>>>, crashed: Arc<Mutex<Option<String>>>) {
    let base = g.mutating_calls();
    g.set_hook(Box::new(move |c| {
        if !c.op.mutates() {
            return GateVerdict::Pass;
        }
        // Calls that are carried out (a crash "before" one is not).
        if !matches!(at, Some((n, false)) if c.n_mut - base == n) {
            log.lock().unwrap().push(c.op);
        }
        match at {
            Some((n, after)) if c.n_mut - base == n => {
                *crashed.lock().unwrap() = Some(format!(
                    "{} backend call {:?} {}",
                    if after { "after" } else { "before" },
                    c.op,
                    c.path.as_ref().map(|p| p.to_string()).unwrap_or_default()
                ));
                if after { GateVerdict::CrashAfter } else { GateVerdict::Crash }
            }
            _ => GateVerdict::Pass,
        }
    }));
}

/// One life of the process: open, (submit or recover), run until the crash or the end.
fn life(w: &World, prev: Option<&Life>, at: At, on_question: OnQuestion) -> Life {
    w.switch.store(false, Ordering::SeqCst);
    let journal_path = w.dir.path().join("journal.sqlite");
    let crashed: Arc<Mutex<Option<String>>> = Default::default();
    let src_log: Arc<Mutex<Vec<GateOp>>> = Default::default();
    let dst_log: Arc<Mutex<Vec<GateOp>>> = Default::default();
    gate_hook(&w.ga, if let At::Src(n, a) = at { Some((n, a)) } else { None }, src_log.clone(), crashed.clone());
    gate_hook(&w.gb, if let At::Dst(n, a) = at { Some((n, a)) } else { None }, dst_log.clone(), crashed.clone());

    let journal = Journal::open(&journal_path).unwrap();
    if prev.is_some() {
        // Recovering twice is the same as recovering once.
        journal.recover().unwrap();
        let once = journal_image(&journal);
        journal.recover().unwrap();
        assert_eq!(once, journal_image(&journal), "a second recovery changed the journal");
    }
    let writes: Arc<Mutex<Vec<String>>> = Default::default();
    let checkpoints = Arc::new(AtomicU64::new(0));
    {
        let (switch, writes, crashed, checkpoints) =
            (w.switch.clone(), writes.clone(), crashed.clone(), checkpoints.clone());
        let seen = AtomicU64::new(0);
        journal.set_fault_hook(Box::new(move |point| {
            if switch.load(Ordering::SeqCst) {
                // A backend call killed the process: the journal is gone with it.
                return FaultAction::CrashBefore;
            }
            writes.lock().unwrap().push(point.to_string());
            if let At::Journal(prefix, n, after) = at
                && point.starts_with(prefix)
                && seen.fetch_add(1, Ordering::SeqCst) + 1 == n
            {
                switch.store(true, Ordering::SeqCst);
                *crashed.lock().unwrap() =
                    Some(format!("{} journal write {point}", if after { "after" } else { "before" }));
                if after && point == "checkpoint" {
                    checkpoints.fetch_add(1, Ordering::SeqCst);
                }
                return if after { FaultAction::CrashAfter } else { FaultAction::CrashBefore };
            }
            if point == "checkpoint" {
                checkpoints.fetch_add(1, Ordering::SeqCst);
            }
            FaultAction::Continue
        }));
    }

    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let mut out = Life { id: prev.and_then(|p| p.id), ..Default::default() };
    let first = prev.is_none();
    rt.block_on(async {
        let resolver = MapResolver::new().with("a", w.ga.arc()).with("b", w.gb.arc());
        let Ok(engine) = Engine::open(journal, Arc::new(resolver), settings()) else {
            assert!(w.switch.load(Ordering::SeqCst), "the engine failed to open without a crash");
            return;
        };
        if first {
            match engine.submit(w.spec.clone()).await {
                Ok(id) => out.id = Some(id),
                Err(e) => assert!(w.switch.load(Ordering::SeqCst), "submit failed without a crash: {e}"),
            }
        }
        let started = Instant::now();
        loop {
            if w.switch.load(Ordering::SeqCst) {
                return;
            }
            let Some(id) = out.id else { break };
            let job = engine.job(id).unwrap();
            let Some(job) = job else { break };
            if job.state.is_finished() {
                break;
            }
            if let Some(q) = engine.pending_questions().into_iter().find(|q| q.job_id == id) {
                assert!(matches!(q.kind, QuestionKind::InterruptedMove { .. }), "unexpected question {:?}", q.kind);
                assert!(!first, "a fresh job asked about an interrupted move");
                out.asked = true;
                let r = match on_question {
                    OnQuestion::Resume => engine.resume(id),
                    OnQuestion::RollBack => engine.roll_back(id),
                };
                if let Err(e) = r {
                    assert!(w.switch.load(Ordering::SeqCst), "answering failed without a crash: {e}");
                }
            }
            assert!(
                started.elapsed() < Duration::from_secs(30),
                "the job neither finished nor crashed: {:?}\njournal writes: {:?}\nbackend calls: {} / {}\n{:?}",
                engine.job(id).unwrap().map(|j| (j.state, j.error)),
                writes.lock().unwrap(),
                w.ga.calls(),
                w.gb.calls(),
                engine.items(id, 0, 100).unwrap().iter().map(|i| (i.op, i.state, i.error.clone())).collect::<Vec<_>>()
            );
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        if let Some(id) = out.id
            && let Some(job) = engine.job(id).unwrap()
        {
            out.state = Some(job.state);
            out.error = job.error;
        }
        engine.shutdown().await;
    });
    // The kill: tasks are dropped where they stand.
    rt.shutdown_timeout(Duration::from_secs(5));
    w.ga.clear_hook();
    w.gb.clear_hook();
    out.crashed_at = crashed.lock().unwrap().clone();
    out.journal_writes = writes.lock().unwrap().clone();
    out.src_calls = src_log.lock().unwrap().clone();
    out.dst_calls = dst_log.lock().unwrap().clone();
    out.checkpoints = checkpoints.load(Ordering::SeqCst) as usize;
    if out.crashed_at.is_some() {
        assert!(w.switch.load(Ordering::SeqCst));
    }
    out
}

/// After the last life: one more start must find nothing to do and change nothing.
fn check_restart_is_quiet(w: &World, last: &Life, when: &str) {
    let before = (w.a.tree(), w.b.tree());
    let again = life(w, Some(last), At::Never, OnQuestion::Resume);
    assert!(!again.asked, "{when}: a finished job asked a question after another restart");
    assert_eq!(again.state, last.state, "{when}: another restart changed the job's state");
    assert!(again.src_calls.is_empty() && again.dst_calls.is_empty(), "{when}: another restart changed the backends");
    assert!(before == (w.a.tree(), w.b.tree()), "{when}: another restart changed files");
}

/// Judge the end state after the final, crash-free life.
fn check_end(w: &World, crashed: &[&Life], last: &Life, when: &str) {
    let first = crashed[0];
    assert!(last.crashed_at.is_none());
    match last.state {
        None => {
            // The crash came before the job reached the journal: nothing may have happened.
            assert!(first.id.is_none() || first.crashed_at.is_some(), "{when}: the job vanished from the journal");
            check_untouched(w, crashed, when);
        }
        Some(JobState::Done) => check_complete(w, crashed, when),
        Some(JobState::Cancelled) => {
            assert!(w.mv, "{when}: a copy ended cancelled: {:?}", last.error);
            let note = last.error.clone().unwrap_or_default();
            assert!(note.contains("everything is where it was"), "{when}: rolled back, but: {note}");
            check_untouched(w, crashed, when);
        }
        Some(other) => panic!("{when}: the job ended {other:?}: {:?}", last.error),
    }
    check_restart_is_quiet(w, last, when);
}

/// All crash points of a life that made `writes` journal writes and the given backend calls.
fn points(l: &Life, stride: usize) -> Vec<At> {
    let mut v = Vec::new();
    for n in 1..=l.journal_writes.len() as u64 {
        v.push(At::Journal("", n, false));
        v.push(At::Journal("", n, true));
    }
    for n in 1..=l.src_calls.len() as u64 {
        v.push(At::Src(n, false));
        v.push(At::Src(n, true));
    }
    for n in 1..=l.dst_calls.len() as u64 {
        v.push(At::Dst(n, false));
        v.push(At::Dst(n, true));
    }
    // A stride keeps both the "before" and the "after" variant of the points it picks.
    v.chunks(2).step_by(stride.max(1)).flatten().copied().collect()
}

struct Summary {
    runs: usize,
    crashes: BTreeSet<String>,
    asked: usize,
}

/// Crash once at every point of the job, recover, and check.
fn crash_everywhere(name: &str, build: &dyn Fn() -> World, answers: &[OnQuestion], stride: usize) -> Summary {
    let w = build();
    let clean = life(&w, None, At::Never, OnQuestion::Resume);
    assert_eq!(clean.state, Some(JobState::Done), "{name}: the job fails even without a crash: {:?}", clean.error);
    check_complete(&w, &[], &format!("{name}, no crash"));
    check_restart_is_quiet(&w, &clean, &format!("{name}, no crash"));
    let mut sum = Summary { runs: 0, crashes: BTreeSet::new(), asked: 0 };
    for at in points(&clean, stride) {
        for &answer in answers {
            let w = build();
            let first = life(&w, None, at, answer);
            let when = format!("{name}: crash {at:?} ({})", first.crashed_at.clone().unwrap_or_default());
            assert!(first.crashed_at.is_some(), "{when}: the crash point was never reached");
            check_safe(&w, &format!("{when}, right after the crash"));
            let second = life(&w, Some(&first), At::Never, answer);
            let when = format!("{when}, then {answer:?} (asked: {})", second.asked);
            check_end(&w, &[&first], &second, &when);
            if second.asked && answer == OnQuestion::RollBack {
                assert_eq!(second.state, Some(JobState::Cancelled), "{when}: roll back was chosen");
            }
            sum.runs += 1;
            sum.asked += second.asked as usize;
            // Strip the path so the set lists kinds of transition.
            let kind = first.crashed_at.unwrap();
            sum.crashes.insert(kind.split(" src/").next().unwrap().split(" out/").next().unwrap().to_string());
        }
    }
    // Every kind of journal write the clean run made was a crash point.
    if stride <= 1 {
        for wr in &clean.journal_writes {
            for side in ["before", "after"] {
                let want = format!("{side} journal write {wr}");
                assert!(sum.crashes.contains(&want), "{name}: never crashed {want}");
            }
        }
    }
    sum
}

/// Crash in the middle of the job, choose roll back, crash again at every
/// point of the roll back, then finish with each possible answer.
fn crash_during_roll_back(name: &str, build: &dyn Fn() -> World, first_crash: At, stride: usize) -> Summary {
    let w = build();
    let first = life(&w, None, first_crash, OnQuestion::RollBack);
    assert!(first.crashed_at.is_some(), "{name}: first crash point {first_crash:?} not reached");
    let clean = life(&w, Some(&first), At::Never, OnQuestion::RollBack);
    assert!(clean.asked, "{name}: the interrupted move did not ask (first crash {:?})", first.crashed_at);
    assert_eq!(clean.state, Some(JobState::Cancelled));
    check_untouched(&w, &[&first], &format!("{name}: roll back without a second crash"));
    let mut sum = Summary { runs: 0, crashes: BTreeSet::new(), asked: 0 };
    for at in points(&clean, stride) {
        for last_answer in [OnQuestion::RollBack, OnQuestion::Resume] {
            let w = build();
            let first = life(&w, None, first_crash, OnQuestion::RollBack);
            check_safe(&w, &format!("{name}: after the first crash"));
            let second = life(&w, Some(&first), at, OnQuestion::RollBack);
            let when = format!(
                "{name}: crash {:?}, roll back, crash {at:?} ({})",
                first.crashed_at.clone().unwrap_or_default(),
                second.crashed_at.clone().unwrap_or_default()
            );
            assert!(second.crashed_at.is_some(), "{when}: the second crash point was never reached");
            check_safe(&w, &format!("{when}, right after the second crash"));
            let third = life(&w, Some(&second), At::Never, last_answer);
            let when = format!("{when}, then {last_answer:?} (asked: {})", third.asked);
            // Once the choice to roll back is in the journal it is carried through, not asked
            // again: "resume" must not be offered for a folder that is partly moved back.
            let at2 = second.crashed_at.clone().unwrap_or_default();
            let before_choice =
                at2.ends_with("journal write recover") || at2 == "before journal write job-state:running";
            assert_eq!(third.asked, before_choice, "{when}: asked again in the middle of a roll back");
            if !third.asked {
                assert_eq!(third.state, Some(JobState::Cancelled), "{when}: {:?}", third.error);
            }
            check_end(&w, &[&first, &second], &third, &when);
            sum.runs += 1;
            sum.asked += third.asked as usize;
            sum.crashes.insert(second.crashed_at.unwrap().split(" src/").next().unwrap().to_string());
        }
    }
    sum
}

const SMALL_TREE: &[(&str, usize)] = &[("a.txt", 5), ("d1/b.bin", 3000), ("d1/d2/c.bin", 700), ("empty.bin", 0)];
/// One file big enough to be segmented (posix) or sent in parts (object stores).
const WITH_BIG: &[(&str, usize)] = &[("small.txt", 5), ("big.bin", 150_000), ("d/x.bin", 3000)];
const ONE: &[(&str, usize)] = &[("only.bin", 2000)];
const ONE_BIG: &[(&str, usize)] = &[("only.bin", 100_000)];

fn must_have(sum: &Summary, what: &[&str]) {
    for w in what {
        assert!(sum.crashes.iter().any(|c| c.contains(w)), "no crash point matched {w:?}; had {:?}", sum.crashes);
    }
}

// ---- Transfers: planned → started → parts written → verified → renamed into place → done ----

#[test]
fn transfer_to_a_filesystem_like_backend() {
    let sum = crash_everywhere(
        "copy posix→posix",
        &|| world(Kind::Posix, Kind::Posix, WITH_BIG, false, false),
        &[OnQuestion::Resume],
        1,
    );
    must_have(
        &sum,
        &[
            "before journal write insert-job",
            "after journal write insert-items",
            "before journal write item-running",
            "after journal write item-running",
            "before journal write finish-item:done",
            "after journal write finish-item:done",
            "before journal write job-state:done",
            "before backend call BeginWrite",
            "before backend call Write",
            "after backend call Write",
            "before backend call Finish",
            "after backend call Finish",
        ],
    );
    assert_eq!(sum.asked, 0, "a copy never asks about an interrupted move");
}

#[test]
fn transfer_to_an_object_store_in_parts() {
    let sum = crash_everywhere(
        "copy posix→s3",
        &|| world(Kind::Posix, Kind::S3, WITH_BIG, false, false),
        &[OnQuestion::Resume],
        1,
    );
    must_have(&sum, &["after backend call Write", "before backend call Finish", "after backend call Finish"]);
}

/// The real disk backend: data goes to `<name>.<id>.lspart` and is renamed into place (SAFE-1).
#[test]
fn transfer_to_the_local_disk() {
    let sum = crash_everywhere(
        "copy posix→local disk",
        &|| world(Kind::Posix, Kind::Local, WITH_BIG, false, false),
        &[OnQuestion::Resume],
        1,
    );
    must_have(&sum, &["after backend call Write", "before backend call Finish", "after backend call Finish"]);
}

#[test]
fn transfer_from_the_local_disk() {
    crash_everywhere(
        "copy local disk→s3",
        &|| world(Kind::Local, Kind::S3, WITH_BIG, false, false),
        &[OnQuestion::Resume],
        1,
    );
}

// ---- Emulated moves: planned → copied → verified → source deleted → done ----

const BOTH: &[OnQuestion] = &[OnQuestion::Resume, OnQuestion::RollBack];
const MOVE_STEPS: &[&str] = &[
    "before journal write move-step:copied",
    "after journal write move-step:copied",
    "before journal write move-step:verified",
    "after journal write move-step:verified",
    "before journal write move-step:source-deleted",
    "after journal write move-step:source-deleted",
    "before journal write move-step:done",
    "after journal write move-step:done",
    "before journal write finish-item:done",
    "after journal write finish-item:done",
];

#[test]
fn move_one_object_on_storj() {
    let sum = crash_everywhere("rename storj", &|| world(Kind::Storj, Kind::Posix, ONE, true, true), BOTH, 1);
    must_have(
        &sum,
        &["before backend call Rename", "after backend call Rename", "before journal write move-step:done"],
    );
}

#[test]
fn move_one_object_on_s3() {
    let sum = crash_everywhere("rename s3", &|| world(Kind::S3, Kind::Posix, ONE, true, true), BOTH, 1);
    must_have(&sum, MOVE_STEPS);
    must_have(
        &sum,
        &[
            "before backend call Copy",
            "after backend call Copy",
            "before backend call Delete",
            "after backend call Delete",
        ],
    );
}

#[test]
fn move_one_object_between_backends() {
    for (ka, kb) in [(Kind::Posix, Kind::S3), (Kind::S3, Kind::Storj), (Kind::Storj, Kind::Local)] {
        let sum = crash_everywhere(&format!("move {ka:?}→{kb:?}"), &|| world(ka, kb, ONE_BIG, true, false), BOTH, 1);
        must_have(&sum, MOVE_STEPS);
        must_have(&sum, &["after backend call Write", "after backend call Finish", "after backend call Delete"]);
    }
}

/// The single-object tests above crash at every point. Folders repeat the
/// same steps per object, so the default run takes every other point of them;
/// `small_folders_every_point` (ignored) takes them all.
const FOLDER_STRIDE: usize = 2;

#[test]
fn move_a_folder_on_storj() {
    let sum = crash_everywhere(
        "rename folder storj",
        &|| world(Kind::Storj, Kind::Posix, SMALL_TREE, true, true),
        BOTH,
        FOLDER_STRIDE,
    );
    assert!(sum.asked > 0, "some crash must leave the move interrupted");
}

#[test]
fn move_a_folder_on_s3() {
    let sum = crash_everywhere(
        "rename folder s3",
        &|| world(Kind::S3, Kind::Posix, SMALL_TREE, true, true),
        BOTH,
        FOLDER_STRIDE,
    );
    assert!(sum.asked > 0);
}

#[test]
fn move_a_folder_between_backends() {
    let sum = crash_everywhere(
        "move folder posix→s3",
        &|| world(Kind::Posix, Kind::S3, SMALL_TREE, true, false),
        BOTH,
        FOLDER_STRIDE,
    );
    assert!(sum.asked > 0);
}

#[test]
fn move_a_folder_from_s3_to_the_local_disk() {
    let sum = crash_everywhere(
        "move folder s3→local disk",
        &|| world(Kind::S3, Kind::Local, SMALL_TREE, true, false),
        BOTH,
        2 * FOLDER_STRIDE,
    );
    assert!(sum.asked > 0);
}

// ---- A crash during roll back ----

/// The journal write that ends the second object's move: the folder is half moved.
const HALF_WAY: At = At::Journal("finish-item:done", 2, true);

#[test]
fn crash_during_roll_back_on_storj() {
    let sum = crash_during_roll_back("storj", &|| world(Kind::Storj, Kind::Posix, SMALL_TREE, true, true), HALF_WAY, 1);
    must_have(
        &sum,
        &["before backend call Rename", "after backend call Rename", "journal write finish-item:cancelled"],
    );
}

#[test]
fn crash_during_roll_back_on_s3() {
    let sum = crash_during_roll_back("s3", &|| world(Kind::S3, Kind::Posix, SMALL_TREE, true, true), HALF_WAY, 1);
    must_have(&sum, &["after backend call Copy", "after backend call Delete", "journal write finish-item:cancelled"]);
}

#[test]
fn crash_during_roll_back_between_backends() {
    let sum =
        crash_during_roll_back("posix→s3", &|| world(Kind::Posix, Kind::S3, SMALL_TREE, true, false), HALF_WAY, 1);
    must_have(&sum, &["after backend call Finish", "after backend call Delete"]);
}

/// Roll back after a crash that fell between "copied" and its journal entry.
#[test]
fn crash_between_copy_and_journal_then_roll_back_with_a_second_crash() {
    for at in [At::Journal("move-step:copied", 2, false), At::Journal("move-step:source-deleted", 2, false)] {
        crash_during_roll_back("s3", &|| world(Kind::S3, Kind::Posix, SMALL_TREE, true, true), at, 1);
    }
}

/// The move finished deleting the original, and then something else took its
/// name, by chance with the same size. A roll back used to see "both are
/// there, so ours is the spare copy" and deleted the only copy of the data.
#[test]
fn regression_roll_back_beside_a_stranger_keeps_the_only_copy() {
    for (ka, step) in [(Kind::S3, "move-step:source-deleted"), (Kind::Posix, "move-step:source-deleted")] {
        let same = ka == Kind::S3;
        let w = world(ka, if same { Kind::Posix } else { Kind::S3 }, SMALL_TREE, true, same);
        let first = life(&w, None, At::Journal(step, 1, true), OnQuestion::Resume);
        assert!(first.crashed_at.is_some());
        let Store::Mem(src) = &w.a else { unreachable!() };
        let Store::Mem(other) = &w.b else { unreachable!() };
        let dst = if same { src } else { other };
        let now = src.tree();
        // The file that has left its old name, and where its copy is.
        // The file that has left its old name; its copy is now the only one.
        let f = w.files.iter().find(|f| !now.contains_key(&f.src)).expect("one original is gone");
        let (old, copy, data) = (f.src.as_str(), f.dst.as_str(), &f.data);
        assert_eq!(dst.get(copy).as_ref(), Some(data));
        let stranger = Bytes::from(vec![b'#'; data.len()]);
        src.put_at(old, stranger.clone(), Some(1));
        let second = life(&w, Some(&first), At::Never, OnQuestion::RollBack);
        assert_eq!(second.state, Some(JobState::Cancelled));
        assert_eq!(dst.get(copy).as_ref(), Some(data), "{ka:?}: the only copy of {old} was deleted");
        assert_eq!(src.get(old), Some(stranger), "{ka:?}: the stranger was replaced");
    }
}

// ---- Checkpoints: "parts written" recorded in the journal ----

/// Checkpoints are written once a second, so this scenario is slowed down
/// until some exist; crash just before and just after the n-th of them.
fn checkpoint_case(kb: Kind, n: u64, lose_partial: bool) {
    {
        for after in [false, true] {
            let w = world(Kind::Posix, kb, &[("big.bin", 400_000)], false, false);
            let Store::Mem(src) = &w.a else { unreachable!() };
            src.faults(|f| f.per_conn_bps = Some(24_000));
            let first = life(&w, None, At::Journal("checkpoint", n, after), OnQuestion::Resume);
            let when = format!("checkpoint {n} after={after} to {kb:?} lose_partial={lose_partial}");
            assert!(first.crashed_at.is_some(), "{when}: no checkpoint was written");
            check_safe(&w, &when);
            src.faults(|f| f.per_conn_bps = None);
            if lose_partial {
                // The partial file disappears while the app is not running (cleaned up,
                // or the upload expired). The journal still lists ranges of it as done.
                match &w.b {
                    Store::Local(root) => {
                        let temps: Vec<String> = w.b.tree().into_keys().filter(|k| is_temp(k)).collect();
                        assert_eq!(temps.len(), 1, "{when}: one temp file expected, found {temps:?}");
                        std::fs::remove_file(root.join(&temps[0])).unwrap();
                    }
                    Store::Mem(m) => {
                        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
                        rt.block_on(async {
                            use ls_vfs::Backend;
                            let ups = m.list_abandoned_uploads().await.unwrap();
                            assert_eq!(ups.len(), 1, "{when}");
                            m.abort_abandoned_upload(&ups[0]).await.unwrap();
                        });
                    }
                }
            }
            let before = src.counters().bytes_read.load(Ordering::Relaxed);
            let second = life(&w, Some(&first), At::Never, OnQuestion::Resume);
            // `check_end` compares the destination with the source byte for byte.
            check_end(&w, &[&first], &second, &when);
            assert_eq!(second.state, Some(JobState::Done));
            let reread = src.counters().bytes_read.load(Ordering::Relaxed) - before;
            if lose_partial {
                assert!(reread >= 400_000, "{when}: only {reread} bytes were read for a file that had to start over");
            } else if after && kb != Kind::S3 {
                assert!(reread < 400_000, "{when}: a journaled checkpoint was not used ({reread} bytes read again)");
            }
        }
    }
}

// Checkpoint 1 is the one written when the writer is created; 2 and 3 carry data.
#[test]
fn crash_around_the_first_data_checkpoint() {
    checkpoint_case(Kind::Posix, 2, false);
}
#[test]
fn crash_around_a_later_checkpoint() {
    checkpoint_case(Kind::Posix, 3, false);
}
#[test]
fn crash_around_a_checkpoint_of_a_multipart_upload() {
    checkpoint_case(Kind::S3, 2, false);
}
#[test]
fn crash_around_a_checkpoint_on_the_local_disk() {
    checkpoint_case(Kind::Local, 3, false);
}
/// The partial file disappears while the app is not running (cleaned up, or
/// the upload expired). The journal still lists ranges of it as done.
#[test]
fn a_checkpoint_whose_partial_upload_is_gone_starts_over() {
    checkpoint_case(Kind::Posix, 3, true);
}
#[test]
fn a_checkpoint_whose_temp_file_is_gone_starts_over() {
    checkpoint_case(Kind::Local, 2, true);
}

/// "Write in place" has no temp file: the partial data is under the final
/// name. If that file is deleted while the app is not running, the journal
/// still lists ranges of it as done; trusting them left holes of zeros in a
/// file reported as complete.
#[test]
fn regression_a_direct_write_whose_file_is_gone_starts_over() {
    for (after, lose) in [(false, true), (true, true), (true, false)] {
        let mut w = world(Kind::Posix, Kind::Local, &[("big.bin", 400_000)], false, false);
        w.spec.options.direct_write = true;
        let Store::Mem(src) = &w.a else { unreachable!() };
        src.faults(|f| f.per_conn_bps = Some(24_000));
        let first = life(&w, None, At::Journal("checkpoint", 3, after), OnQuestion::Resume);
        let when = format!("direct write, checkpoint 3 after={after} lose={lose}");
        assert!(first.crashed_at.is_some(), "{when}: no checkpoint was written");
        src.faults(|f| f.per_conn_bps = None);
        let Store::Local(root) = &w.b else { unreachable!() };
        let partial = root.join("out").join("big.bin");
        assert!(partial.is_file(), "{when}: a direct write keeps its data under the final name");
        if lose {
            std::fs::remove_file(&partial).unwrap();
        }
        let before = src.counters().bytes_read.load(Ordering::Relaxed);
        let second = life(&w, Some(&first), At::Never, OnQuestion::Resume);
        check_end(&w, &[&first], &second, &when);
        assert_eq!(second.state, Some(JobState::Done));
        let reread = src.counters().bytes_read.load(Ordering::Relaxed) - before;
        if lose {
            assert!(reread >= 400_000, "{when}: only {reread} bytes were read for a file that had to start over");
        } else {
            assert!(reread < 400_000, "{when}: the file was intact but its checkpoint was not used");
        }
    }
}

// ---- A destination name that is already taken (REN-6) ----

/// Something else already has the destination name, with the same size as
/// the source. A crash and restart must not turn it into "our copy": the
/// source would then be deleted on the strength of a size comparison.
#[test]
fn a_stranger_with_the_same_size_is_never_taken_for_our_copy() {
    for (ka, kb, same) in
        [(Kind::S3, Kind::Posix, true), (Kind::Storj, Kind::Posix, true), (Kind::Posix, Kind::S3, false)]
    {
        let build = || {
            let mut w = world(ka, kb, ONE, true, same);
            let stranger = payload(2000, 999);
            assert!(stranger != w.files[0].data);
            if same {
                w.a.put("out/only.bin", stranger)
            } else {
                w.b.put("out/only.bin", stranger)
            };
            w.initial_a = w.a.tree();
            w.initial_b = w.b.tree();
            w
        };
        let name = format!("{ka:?}→{kb:?} with the name taken");
        let w = build();
        let clean = life(&w, None, At::Never, OnQuestion::Resume);
        assert_eq!(clean.state, Some(JobState::Failed), "{name}: without a terminal a conflict is a failure");
        assert!(clean.error.clone().unwrap_or_default().contains("already exists"), "{name}: {:?}", clean.error);
        assert!(w.a.tree() == w.initial_a && w.b.tree() == w.initial_b, "{name}: a refused move changed something");
        for at in points(&clean, 1) {
            for answer in [OnQuestion::Resume, OnQuestion::RollBack] {
                let w = build();
                let first = life(&w, None, at, answer);
                let second = life(&w, Some(&first), At::Never, answer);
                let when = format!("{name}: crash {at:?} ({:?}), then {answer:?}", first.crashed_at);
                assert!(
                    w.a.tree() == w.initial_a && w.b.tree() == w.initial_b,
                    "{when}: the source or the file that was already there changed. Job: {:?} {:?}",
                    second.state,
                    second.error
                );
                assert_ne!(second.state, Some(JobState::Done), "{when}: reported as moved");
            }
        }
    }
}

// ---- Long runs ----

fn big_tree() -> Vec<(String, usize)> {
    (0..40).map(|i| (format!("d{}/f{i}.bin", i % 5), 200 + i * 37)).collect()
}

fn big_world(ka: Kind, kb: Kind, same: bool) -> World {
    let t = big_tree();
    let refs: Vec<(&str, usize)> = t.iter().map(|(n, s)| (n.as_str(), *s)).collect();
    world(ka, kb, &refs, true, same)
}

/// Folders with many objects, sampled in the default run (every 17th point).
#[test]
fn move_a_folder_with_many_objects_sampled() {
    for (ka, same) in [(Kind::Storj, true), (Kind::S3, true)] {
        let sum = crash_everywhere(&format!("big folder {ka:?}"), &|| big_world(ka, Kind::Posix, same), BOTH, 17);
        assert!(sum.asked > 0);
    }
}

/// `cargo test -p ls-engine --test crash -- --ignored` (a few minutes).
#[test]
#[ignore = "long run: every crash point of the small folder moves"]
fn small_folders_every_point() {
    for (ka, kb, same) in [
        (Kind::Storj, Kind::Posix, true),
        (Kind::S3, Kind::Posix, true),
        (Kind::Posix, Kind::S3, false),
        (Kind::S3, Kind::Local, false),
    ] {
        let name = format!("folder {ka:?}→{kb:?} (same backend: {same})");
        let sum = crash_everywhere(&name, &|| world(ka, kb, SMALL_TREE, true, same), BOTH, 1);
        eprintln!("{name}: {} runs, {} asked, {} kinds of crash point", sum.runs, sum.asked, sum.crashes.len());
        if ka != Kind::Storj {
            must_have(&sum, MOVE_STEPS);
        }
        assert!(sum.asked > 0);
    }
}

/// `cargo test -p ls-engine --test crash -- --ignored` (several minutes).
#[test]
#[ignore = "long run: every crash point of a 40-object folder move, on storj-like and S3-like backends"]
fn move_a_folder_with_many_objects_every_point() {
    for (ka, kb, same) in
        [(Kind::Storj, Kind::Posix, true), (Kind::S3, Kind::Posix, true), (Kind::Posix, Kind::S3, false)]
    {
        let sum = crash_everywhere(&format!("big folder {ka:?}→{kb:?}"), &|| big_world(ka, kb, same), BOTH, 1);
        eprintln!("{ka:?}→{kb:?}: {} runs, {} asked, {} kinds of crash point", sum.runs, sum.asked, sum.crashes.len());
        let half = At::Journal("finish-item:done", 20, true);
        let sum = crash_during_roll_back(&format!("big folder {ka:?}→{kb:?}"), &|| big_world(ka, kb, same), half, 1);
        eprintln!("{ka:?}→{kb:?} roll back: {} runs", sum.runs);
    }
}
