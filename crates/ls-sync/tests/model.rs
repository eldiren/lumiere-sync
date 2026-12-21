//! Model test for synchronization (spec §12.2, SYNC-1, SYNC-4, SYNC-5, SYNC-11).
//!
//! A small reference model says what two folders must look like after a run,
//! for each of the three modes. The real thing (compare, plan, run through
//! the engine, with the state database) is then driven through several
//! consecutive rounds of random changes on both sides: new files, edits,
//! deletions, renames, and every kind of conflict (edited on both sides,
//! edited here and deleted there), under each conflict rule. After every
//! round the two folders must be exactly what the model says, and a second
//! comparison must find nothing left to do.
//!
//! Default run: 40 cases of up to four rounds. Long run (2,000 cases; each
//! case runs real engine jobs, so 50,000 would take hours):
//! `cargo test -p ls-sync --test model -- --ignored`

mod common;

use bytes::Bytes;
use common::*;
use ls_sync::*;
use ls_testkit::MemBackend;
use ls_vfs::Backend;
use proptest::prelude::*;
use proptest::test_runner::{Config, TestCaseError, TestRunner};
use std::collections::BTreeMap;
use std::sync::Arc;

/// `ls_sync` has a `Result` of its own.
type Check = std::result::Result<(), TestCaseError>;

const PATHS: [&str; 6] = ["a.txt", "b.txt", "d/a.txt", "d/b.txt", "d/e/c.txt", "h.txt"];

/// A file as the model sees it: what is in it and when it was written.
/// Every write gets a later time than all before it, ten seconds apart.
#[derive(Clone, Debug, PartialEq)]
struct F {
    data: Bytes,
    time: i64,
}

type Side = BTreeMap<String, F>;

#[derive(Clone, Copy, Debug)]
enum Edit {
    Nothing,
    Delete,
    Write,
    /// Rename to the path with this index, if that name is free.
    Rename(usize),
}

fn edit() -> impl Strategy<Value = Edit> {
    prop_oneof![
        4 => Just(Edit::Nothing),
        2 => Just(Edit::Delete),
        3 => Just(Edit::Write),
        2 => (0..PATHS.len()).prop_map(Edit::Rename),
    ]
}

/// One round: an edit for each path on each side.
type Round = Vec<(Edit, Edit)>;

#[derive(Clone, Debug)]
struct Case {
    mode: u8,
    rule: u8,
    file_ids: bool,
    start: Vec<(Option<u8>, Option<u8>)>,
    rounds: Vec<Round>,
}

fn case() -> impl Strategy<Value = Case> {
    (
        0u8..3,
        0u8..3,
        any::<bool>(),
        proptest::collection::vec((proptest::option::of(0u8..3), proptest::option::of(0u8..3)), PATHS.len()),
        proptest::collection::vec(proptest::collection::vec((edit(), edit()), PATHS.len()), 1..4),
    )
        .prop_map(|(mode, rule, file_ids, start, rounds)| Case { mode, rule, file_ids, start, rounds })
}

struct World {
    rig: Rig,
    job: SyncJob,
    left: Side,
    right: Side,
    /// What both sides held when a path was last in sync (the state database, in the model).
    base: Side,
    clock: i64,
}

impl World {
    fn write(&mut self, left: bool, path: &str) {
        self.clock += 1;
        let f = F {
            data: Bytes::from(format!("{path} #{} {}", self.clock, "x".repeat(self.clock as usize % 7))),
            time: T0 + self.clock * 10_000,
        };
        let (b, side) = if left { (&self.rig.l, &mut self.left) } else { (&self.rig.r, &mut self.right) };
        b.put_at(&format!("data/{path}"), f.data.clone(), Some(f.time));
        side.insert(path.to_string(), f);
    }

    async fn apply(&mut self, left: bool, path: &str, e: Edit) {
        let (b, side): (&MemBackend, &mut Side) =
            if left { (&self.rig.l, &mut self.left) } else { (&self.rig.r, &mut self.right) };
        match e {
            Edit::Nothing => {}
            Edit::Delete => {
                if side.remove(path).is_some() {
                    b.remove(&format!("data/{path}"));
                }
            }
            Edit::Write => self.write(left, path),
            Edit::Rename(to) => {
                let to = PATHS[to];
                if side.contains_key(path) && !side.contains_key(to) {
                    // A real rename, so that a backend with file ids reports the same file under a new name.
                    b.native_rename(
                        &ls_testkit::vp(&format!("data/{path}")),
                        &ls_testkit::vp(&format!("data/{to}")),
                        false,
                    )
                    .await
                    .unwrap();
                    let f = side.remove(path).unwrap();
                    side.insert(to.to_string(), f);
                }
            }
        }
    }

    /// The reference model: what one run must do.
    /// Returns the paths where the rule "keep both" applies.
    fn model_run(&mut self, held: &[String]) -> Vec<String> {
        let mut keep_both = Vec::new();
        let paths: Vec<String> = self
            .left
            .keys()
            .chain(self.right.keys())
            .chain(self.base.keys())
            .cloned()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        for p in paths {
            let (l, r, b) = (self.left.get(&p).cloned(), self.right.get(&p).cloned(), self.base.get(&p).cloned());
            let newer = |l: &F, r: &F| if l.time > r.time { l.clone() } else { r.clone() };
            // What each side holds afterwards; `None` in the outer option means "left as it is".
            let both: Option<Option<F>> =
                match self.job.mode {
                    Mode::Mirror => {
                        self.set(false, &p, l);
                        continue;
                    }
                    Mode::Update => {
                        if let Some(l) = l
                            && r.as_ref().is_none_or(|r| l.time > r.time)
                        {
                            self.set(false, &p, Some(l));
                        }
                        continue;
                    }
                    _ if l == r => Some(l),
                    _ => match (l, r, b) {
                        // SYNC-4: without a record nothing is a deletion; the newer of two copies wins.
                        (Some(l), None, None) => Some(Some(l)),
                        (None, Some(r), None) => Some(Some(r)),
                        (Some(l), Some(r), None) => Some(Some(newer(&l, &r))),
                        // Deleted on one side, untouched on the other: the deletion travels.
                        (Some(l), None, Some(b)) if l == b => Some(None),
                        (None, Some(r), Some(b)) if r == b => Some(None),
                        // Deleted on one side, changed on the other: a conflict; any rule but "ask" keeps the file.
                        (Some(x), None, Some(_)) | (None, Some(x), Some(_)) => {
                            if self.job.conflicts == ConflictRule::Ask { None } else { Some(Some(x)) }
                        }
                        // Changed on one side only: the change travels.
                        (Some(l), Some(r), Some(b)) if l == b => Some(Some(r)),
                        (Some(l), Some(r), Some(b)) if r == b => Some(Some(l)),
                        // Changed on both.
                        (Some(l), Some(r), Some(_)) => match self.job.conflicts {
                            ConflictRule::Ask => None,
                            ConflictRule::KeepBoth if held.contains(&p) => None,
                            ConflictRule::KeepNewer => Some(Some(newer(&l, &r))),
                            ConflictRule::KeepBoth => {
                                keep_both.push(p.clone());
                                // The left copy keeps the name; the right copy is checked by the caller.
                                Some(Some(l))
                            }
                        },
                        (None, None, _) => Some(None),
                    },
                };
            if let Some(f) = both {
                self.set(true, &p, f.clone());
                self.set(false, &p, f.clone());
                match f {
                    Some(f) => self.base.insert(p, f),
                    None => self.base.remove(&p),
                };
            }
        }
        keep_both
    }

    fn set(&mut self, left: bool, path: &str, f: Option<F>) {
        let side = if left { &mut self.left } else { &mut self.right };
        match f {
            Some(f) => side.insert(path.to_string(), f),
            None => side.remove(path),
        };
    }

    fn actual(b: &MemBackend) -> BTreeMap<String, Bytes> {
        b.tree().into_iter().filter_map(|(k, v)| k.strip_prefix("data/").map(|k| (k.to_string(), v))).collect()
    }

    fn expected(side: &Side) -> BTreeMap<String, Bytes> {
        side.iter().map(|(k, f)| (k.clone(), f.data.clone())).collect()
    }

    /// Compare, plan, run; then check both folders against the model.
    async fn sync_and_check(&mut self, round: usize) -> Check {
        let (before_l, before_r) = (self.left.clone(), self.right.clone());
        let plan = self.rig.plan(&self.job).await;
        let opts = RunOptions { override_guard: true, ..self.rig.run_opts() };
        let report = run(&self.rig.engine, &self.job, &plan, Some(&self.rig.state), &opts).await.unwrap();
        prop_assert!(report.failed.is_empty(), "round {round}: failed: {:?}", report.failed);
        // The one thing that may be left out: a "keep both" whose name for the kept copy is in
        // use, which happens when two conflicts on one file fall in the same second. It stays
        // a conflict, as under the rule "ask".
        let held: Vec<String> =
            report.skipped.iter().filter(|p| p.message == NAME_TAKEN).map(|p| p.path.clone()).collect();
        prop_assert!(
            held.len() == report.skipped.len() && (held.is_empty() || self.job.conflicts == ConflictRule::KeepBoth),
            "round {round}: skipped: {:?}",
            report.skipped
        );

        let keep_both = self.model_run(&held);
        let (mut got_l, mut got_r) = (Self::actual(&self.rig.l), Self::actual(&self.rig.r));
        // "Keep both": the right copy must now exist on both sides under one new name.
        for p in &keep_both {
            let theirs = before_r[p].clone();
            let name =
                got_l.iter().find(|(k, v)| !self.left.contains_key(*k) && **v == theirs.data).map(|(k, _)| k.clone());
            let Some(name) = name else {
                return Err(TestCaseError::fail(format!(
                    "round {round}: {p} changed on both sides with the rule \"keep both\", but the right copy is gone. Left has {:?}",
                    got_l.keys()
                )));
            };
            prop_assert!(name != *p && name.contains("conflict"), "round {round}: the kept copy is named {name}");
            for side in [true, false] {
                self.set(side, &name, Some(theirs.clone()));
            }
            self.base.insert(name, theirs);
            prop_assert_eq!(&before_l[p].data, &got_l[p], "round {}: the left copy of {} keeps its name", round, p);
        }
        let plan_text = || {
            plan.rows()
                .iter()
                .map(|r| format!("{} {:?} ({})", r.path(), r.op, r.reason))
                .collect::<Vec<_>>()
                .join("\n  ")
        };
        let (want_l, want_r) = (Self::expected(&self.left), Self::expected(&self.right));
        prop_assert!(
            got_l == want_l,
            "round {round}: the left side is wrong.\n want {:?}\n  got {:?}\n plan:\n  {}",
            names(&want_l, &got_l),
            names(&got_l, &want_l),
            plan_text()
        );
        prop_assert!(
            got_r == want_r,
            "round {round}: the right side is wrong.\n want {:?}\n  got {:?}\n plan:\n  {}",
            names(&want_r, &got_r),
            names(&got_r, &want_r),
            plan_text()
        );
        got_l.clear();
        got_r.clear();

        // What every mode promises, whatever the model says.
        match self.job.mode {
            Mode::Mirror => prop_assert_eq!(&self.left, &before_l, "a mirror changed the left side"),
            Mode::Update => {
                prop_assert_eq!(&self.left, &before_l, "an update changed the left side");
                let t = plan.totals();
                prop_assert_eq!(t.delete_left + t.delete_right + t.delete_folders_left + t.delete_folders_right, 0);
                prop_assert!(before_r.keys().all(|k| self.right.contains_key(k)), "an update deleted a file");
            }
            _ => {}
        }
        // Run again at once: there is nothing left to carry out.
        let again = self.rig.plan(&self.job).await;
        prop_assert!(
            again.is_empty() || !held.is_empty(),
            "round {round}: a second run still wants to do something: {:?}",
            again
                .rows()
                .iter()
                .filter(|r| r.op != Operation::Nothing)
                .map(|r| (r.path().to_string(), r.op))
                .collect::<Vec<_>>()
        );
        Ok(())
    }
}

/// The entries of `a` that `b` lacks or has differently.
fn names(a: &BTreeMap<String, Bytes>, b: &BTreeMap<String, Bytes>) -> Vec<String> {
    a.iter()
        .filter(|(k, v)| b.get(*k) != Some(*v))
        .map(|(k, v)| format!("{k}={:?}", String::from_utf8_lossy(v)))
        .collect()
}

async fn check(c: Case) -> Check {
    let (l, r) = (MemBackend::posix("l"), MemBackend::posix("r"));
    let rig = if c.file_ids {
        // Renames can be recognized as such (SYNC-5).
        let (lb, rb) = (Arc::new(Wrap::new(&l).file_ids()), Arc::new(Wrap::new(&r).file_ids()));
        Rig::with(l, r, lb, rb)
    } else {
        Rig::of(l, r)
    };
    let mut job = rig.job(match c.mode {
        0 => Mode::Mirror,
        1 => Mode::Update,
        _ => Mode::TwoWay,
    });
    job.conflicts = match c.rule {
        0 => ConflictRule::Ask,
        1 => ConflictRule::KeepNewer,
        _ => ConflictRule::KeepBoth,
    };
    let mut w = World { rig, job, left: Side::new(), right: Side::new(), base: Side::new(), clock: 0 };
    // The folders exist even when they start empty.
    w.rig.l.mkdir(&ls_testkit::vp("data")).await.unwrap();
    w.rig.r.mkdir(&ls_testkit::vp("data")).await.unwrap();
    // Before the first run: files that exist on one side, on both and the same, on both and different.
    // Every path and version has a time of its own: two different files with the same
    // size and the same time cannot be told apart by a comparison of time and size, and
    // a rename could otherwise produce exactly that.
    for (i, (path, (lv, rv))) in PATHS.iter().zip(&c.start).enumerate() {
        let file = |v: u8| F {
            data: Bytes::from(format!("{path} v{v}")),
            time: T0 - 1_000_000 + i64::from(v) * 100_000 + i as i64 * 5_000,
        };
        if let Some(v) = lv {
            w.rig.l.put_at(&format!("data/{path}"), file(*v).data, Some(file(*v).time));
            w.left.insert(path.to_string(), file(*v));
        }
        if let Some(v) = rv {
            w.rig.r.put_at(&format!("data/{path}"), file(*v).data, Some(file(*v).time));
            w.right.insert(path.to_string(), file(*v));
        }
    }
    w.sync_and_check(0).await?;
    for (i, round) in c.rounds.iter().enumerate() {
        for (path, (le, re)) in PATHS.iter().zip(round) {
            w.apply(true, path, *le).await;
            w.apply(false, path, *re).await;
        }
        w.sync_and_check(i + 1).await?;
    }
    Ok(())
}

fn run_case(c: Case) -> Check {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(check(c))
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 40, failure_persistence: None, ..ProptestConfig::default() })]

    #[test]
    fn several_runs_match_the_reference_model(c in case()) {
        run_case(c)?;
    }
}

fn fixed(mode: u8, rule: u8, file_ids: bool, start: &[(Option<u8>, Option<u8>)], rounds: &[&[(usize, Edit, Edit)]]) {
    let mut s = vec![(None, None); PATHS.len()];
    s[..start.len()].copy_from_slice(start);
    let rounds = rounds
        .iter()
        .map(|r| {
            let mut round = vec![(Edit::Nothing, Edit::Nothing); PATHS.len()];
            for (i, l, r) in r.iter() {
                round[*i] = (*l, *r);
            }
            round
        })
        .collect();
    run_case(Case { mode, rule, file_ids, start: s, rounds }).unwrap();
}

/// The cases the random test must not be left to find by luck.
#[test]
fn every_kind_of_conflict_in_every_mode_and_rule() {
    use Edit::*;
    let both = [(Some(0), Some(0)), (Some(1), Some(1)), (Some(0), Some(2)), (Some(1), None), (None, Some(1))];
    for mode in 0..3 {
        for rule in 0..3 {
            for file_ids in [false, true] {
                // Edited on both sides; edited here, deleted there; deleted on both; then more of the same.
                fixed(
                    mode,
                    rule,
                    file_ids,
                    &both,
                    &[
                        &[(0, Write, Write), (1, Write, Delete), (2, Delete, Write), (3, Delete, Delete)],
                        &[(0, Delete, Write), (1, Write, Write), (2, Write, Nothing), (4, Nothing, Delete)],
                        &[(0, Write, Nothing), (1, Nothing, Delete), (2, Delete, Nothing)],
                    ],
                );
                // Renames: on one side, on both sides to different names, onto a name the other side just used.
                fixed(
                    mode,
                    rule,
                    file_ids,
                    &both,
                    &[
                        &[(0, Rename(5), Nothing), (1, Nothing, Rename(3))],
                        &[(5, Rename(0), Rename(4)), (3, Write, Rename(1))],
                        &[(0, Rename(5), Write), (1, Delete, Rename(2))],
                    ],
                );
            }
        }
    }
}

/// Long run: `cargo test -p ls-sync --test model -- --ignored`
#[test]
#[ignore = "long run: 2,000 cases of up to four rounds, each through the real engine"]
fn long_run_2k() {
    let mut r = TestRunner::new(Config { cases: 2_000, failure_persistence: None, ..Config::default() });
    r.run(&case(), run_case).unwrap();
}
