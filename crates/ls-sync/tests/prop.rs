//! Property test for the central safety claim: for random trees and a random
//! mode, carrying out the plan makes the two sides satisfy the mode's
//! contract, and Update never deletes anything.

mod common;

use common::*;
use ls_sync::*;
use proptest::prelude::*;
use std::collections::BTreeMap;

const PATHS: [&str; 7] = ["a.txt", "b.txt", "d/a.txt", "d/b.txt", "d/e/c.txt", "f/g.txt", "h.txt"];

type Tree = BTreeMap<String, bytes::Bytes>;

/// A file's version decides both its content and its time, so two copies are
/// either identical or clearly older / newer.
fn content(path: &str, version: u8) -> String {
    format!("{path} v{version} {}", "x".repeat(version as usize))
}

fn put(b: &ls_testkit::MemBackend, path: &str, version: u8) {
    b.put_at(&format!("data/{path}"), content(path, version), Some(T0 + i64::from(version) * 10_000));
}

fn expected(files: &BTreeMap<&str, u8>) -> Tree {
    files.iter().map(|(p, v)| (format!("data/{p}"), bytes::Bytes::from(content(p, *v)))).collect()
}

async fn go(rig: &Rig, job: &SyncJob) -> Plan {
    let p = rig.plan(job).await;
    // The guards are tested on their own; here every plan runs.
    let opts = RunOptions { override_guard: true, ..rig.run_opts() };
    let rep = run(&rig.engine, job, &p, Some(&rig.state), &opts).await.unwrap();
    assert!(rep.is_complete(), "failed: {:?} skipped: {:?}", rep.failed, rep.skipped);
    p
}

type Versions = Vec<(Option<u8>, Option<u8>)>;

async fn check(mode: u8, start: Versions, edits: Vec<u8>) {
    let rig = Rig::new();
    let mut left: BTreeMap<&str, u8> = BTreeMap::new();
    let mut right: BTreeMap<&str, u8> = BTreeMap::new();
    for (path, (l, r)) in PATHS.iter().zip(&start) {
        if let Some(v) = l {
            put(&rig.l, path, *v);
            left.insert(path, *v);
        }
        if let Some(v) = r {
            put(&rig.r, path, *v);
            right.insert(path, *v);
        }
    }
    match mode {
        0 => {
            let p = go(&rig, &rig.job(Mode::Mirror)).await;
            assert_eq!(rig.l.tree(), expected(&left), "a mirror never changes the left side");
            assert_eq!(rig.r.tree(), expected(&left), "the right side matches the left");
            assert_eq!(p.totals().create_left + p.totals().update_left + p.totals().delete_left, 0);
        }
        1 => {
            let p = go(&rig, &rig.job(Mode::Update)).await;
            let t = p.totals();
            assert_eq!(t.delete_left + t.delete_right + t.delete_folders_left + t.delete_folders_right, 0);
            assert_eq!(rig.l.tree(), expected(&left), "an update never changes the left side");
            let mut want = right.clone();
            for (path, v) in &left {
                // New on the left, or newer on the left.
                if right.get(path).is_none_or(|r| r < v) {
                    want.insert(path, *v);
                }
            }
            assert_eq!(rig.r.tree(), expected(&want));
            assert!(right.keys().all(|p| rig.r.exists(&format!("data/{p}"))), "an update never deletes");
        }
        _ => {
            let mut job = rig.job(Mode::TwoWay);
            job.conflicts = ConflictRule::KeepNewer;
            let p = go(&rig, &job).await;
            let t = p.totals();
            assert_eq!(t.delete_left + t.delete_right, 0, "on the first run nothing is a deletion");
            // Everything from both sides, the newer version where they differ.
            let mut want = left.clone();
            for (path, v) in &right {
                let e = want.entry(path).or_insert(*v);
                *e = (*e).max(*v);
            }
            assert_eq!(rig.l.tree(), expected(&want));
            assert_eq!(rig.r.tree(), expected(&want));
            assert!(rig.plan(&job).await.rows().is_empty(), "a second run finds nothing to do");

            // Now each side changes on its own, and the next run carries that over.
            let existing: Vec<&str> = want.keys().copied().collect();
            for (path, edit) in existing.iter().zip(&edits) {
                match edit {
                    1 => {
                        rig.l.remove(&format!("data/{path}"));
                        want.remove(path);
                    }
                    2 => {
                        rig.r.remove(&format!("data/{path}"));
                        want.remove(path);
                    }
                    3 => {
                        put(&rig.l, path, 20);
                        want.insert(path, 20);
                    }
                    4 => {
                        put(&rig.r, path, 21);
                        want.insert(path, 21);
                    }
                    5 => {
                        // Edited on both sides: the newer edit wins by the job's rule.
                        put(&rig.l, path, 22);
                        put(&rig.r, path, 23);
                        want.insert(path, 23);
                    }
                    _ => {}
                }
            }
            go(&rig, &job).await;
            assert_eq!(rig.l.tree(), expected(&want), "deletions and edits arrived on the left");
            assert_eq!(rig.r.tree(), expected(&want), "deletions and edits arrived on the right");
            assert!(rig.plan(&job).await.rows().is_empty());
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 48, failure_persistence: None, ..ProptestConfig::default() })]

    #[test]
    fn executing_a_plan_satisfies_the_modes_contract(
        mode in 0u8..3,
        start in proptest::collection::vec((proptest::option::of(0u8..4), proptest::option::of(0u8..4)), PATHS.len()),
        edits in proptest::collection::vec(0u8..6, PATHS.len()),
    ) {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(check(mode, start, edits));
    }
}
