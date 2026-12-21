//! End-to-end tests: compare, plan and run against in-memory backends and a real engine.

mod common;

use common::*;
use ls_engine::Action;
use ls_sync::plan::{PHASE_COPIES, PHASE_MOVES};
use ls_sync::*;
use ls_testkit::{MemBackend, payload, vp};
use ls_vfs::{ErrorKind, NameRules};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tokio_util::sync::CancellationToken;

const SEC: i64 = 1000;

fn mixed(rig: &Rig) {
    rig.l.put("data/same.txt", "same");
    rig.r.put("data/same.txt", "same");
    rig.l.put("data/only_l.txt", "left only");
    rig.r.put("data/only_r.txt", "right only!");
    rig.l.put_at("data/newer_l.txt", "new left", Some(T0 + 10 * SEC));
    rig.r.put_at("data/newer_l.txt", "old", Some(T0));
    rig.l.put_at("data/newer_r.txt", "old", Some(T0));
    rig.r.put_at("data/newer_r.txt", "new right", Some(T0 + 10 * SEC));
    rig.l.put("data/diff.txt", "12345");
    rig.r.put("data/diff.txt", "123");
    rig.l.put("data/sub/deep/x.txt", "x");
    rig.r.put("data/gone/dir/y.txt", "y");
}

async fn compare_bare(rig: &Rig, job: &SyncJob, state: Option<&StateDb>) -> Comparison {
    let (opts, cancel) = (CompareOptions::default(), CancellationToken::new());
    compare(job, &job.pairs[0], rig.lb.clone(), rig.rb.clone(), state, &opts, no_progress(), &cancel).await.unwrap()
}

#[tokio::test]
async fn compare_classifies_every_category() {
    let rig = Rig::new();
    mixed(&rig);
    let c = rig.compare(&rig.job(Mode::Mirror)).await;
    let cat = |p: &str| diff(&c, p).category;
    assert_eq!(cat("only_l.txt"), Category::LeftOnly);
    assert_eq!(cat("only_r.txt"), Category::RightOnly);
    assert_eq!(cat("newer_l.txt"), Category::LeftNewer);
    assert_eq!(cat("newer_r.txt"), Category::RightNewer);
    assert_eq!(cat("diff.txt"), Category::Different);
    assert_eq!(cat("sub"), Category::LeftOnly);
    assert!(diff(&c, "sub").is_dir);
    assert_eq!(c.equal_files, 1);
    assert!(c.diffs.iter().all(|d| d.display_path() != "same.txt"));
    assert_eq!((c.left.files, c.right.files), (6, 6));
    assert_eq!(c.state_rows, 0);
    // In key order, so parents come before their children.
    let keys: Vec<&str> = c.diffs.iter().map(|d| &*d.key).collect();
    let mut sorted = keys.clone();
    sorted.sort_unstable();
    assert_eq!(keys, sorted);
}

#[tokio::test]
async fn mirror_makes_right_match_left() {
    let rig = Rig::new();
    mixed(&rig);
    rig.l.arc().mkdir(&vp("data/empty")).await.unwrap();
    let job = rig.job(Mode::Mirror);
    let p = rig.plan(&job).await;
    assert_eq!(row(&p, "only_l.txt").op, Operation::CreateRight);
    assert_eq!(row(&p, "only_r.txt").op, Operation::DeleteRight);
    assert_eq!(row(&p, "newer_l.txt").op, Operation::UpdateRight);
    assert_eq!(row(&p, "newer_r.txt").op, Operation::UpdateRight);
    assert_eq!(row(&p, "diff.txt").op, Operation::UpdateRight);
    assert!(!row(&p, "only_r.txt").reason.is_empty());
    let t = *p.totals();
    assert_eq!((t.create_right, t.update_right, t.delete_right), (2, 3, 2));
    assert_eq!((t.create_folders_right, t.delete_folders_right), (3, 2));
    assert_eq!((t.create_left, t.update_left, t.delete_left, t.unresolved_conflicts), (0, 0, 0, 0));
    assert_eq!(t.bytes_to_right, 9 + 1 + 8 + 3 + 5);
    assert_eq!(t.bytes_deleted_right, 11 + 1);
    assert!(p.guard(&job.guard).is_none(), "2 of 6 files is under the limit");

    // SYNC-7: moves, deletes (children first), folders (parents first), copies.
    let actions = p.to_actions();
    assert!(actions.windows(2).all(|w| w[0].0 <= w[1].0), "phases ascend");
    let pos = |f: &dyn Fn(&Action) -> bool| actions.iter().position(|(_, a)| f(a)).unwrap();
    let del = |path: &'static str| move |a: &Action| matches!(a, Action::Delete { at, .. } if at.path.as_str() == path);
    let mk = |path: &'static str| move |a: &Action| matches!(a, Action::Mkdir(l) if l.path.as_str() == path);
    assert!(pos(&del("data/gone/dir/y.txt")) < pos(&del("data/gone/dir")));
    assert!(pos(&del("data/gone/dir")) < pos(&del("data/gone")));
    assert!(pos(&del("data/gone")) < pos(&mk("data/sub")));
    assert!(pos(&mk("data/sub")) < pos(&mk("data/sub/deep")));
    assert!(pos(&mk("data/sub/deep")) < pos(&|a| matches!(a, Action::Copy { .. })));

    let before = rig.l.tree();
    let rep = rig.run(&job, &p).await;
    assert!(rep.is_complete(), "{:?} {:?}", rep.failed, rep.skipped);
    assert_eq!(rep.completed, p.rows().len() as u64);
    assert_eq!(rig.r.tree(), before);
    assert_eq!(rig.l.tree(), before, "the left side is never touched by a mirror");
    assert!(rig.r.exists("data/empty") && !rig.r.exists("data/gone"));
    let again = rig.plan(&job).await;
    assert!(again.rows().is_empty(), "{:?}", paths(&again));
}

#[tokio::test]
async fn update_copies_new_and_changed_and_never_deletes() {
    let rig = Rig::new();
    mixed(&rig);
    let job = rig.job(Mode::Update);
    let p = rig.plan(&job).await;
    assert_eq!(row(&p, "only_l.txt").op, Operation::CreateRight);
    assert_eq!(row(&p, "newer_l.txt").op, Operation::UpdateRight);
    assert_eq!(row(&p, "only_r.txt").op, Operation::Nothing);
    assert_eq!(row(&p, "newer_r.txt").op, Operation::Nothing);
    // Same time, different size: nobody can say which is right.
    assert!(row(&p, "diff.txt").is_unresolved_conflict());
    let t = *p.totals();
    assert_eq!((t.delete_left, t.delete_right, t.delete_folders_left, t.delete_folders_right), (0, 0, 0, 0));
    assert_eq!(t.unresolved_conflicts, 1);
    assert!(p.to_actions().iter().all(|(_, a)| !matches!(a, Action::Delete { .. } | Action::Move { .. })));
    let (lb, rb) = (rig.l.tree(), rig.r.tree());
    let rep = rig.run(&job, &p).await;
    assert_eq!(rep.unresolved_conflicts, 1);
    assert_eq!(rig.l.tree(), lb);
    assert_eq!(rig.r.get("data/only_l.txt").unwrap(), "left only");
    assert_eq!(rig.r.get("data/newer_l.txt").unwrap(), "new left");
    assert_eq!(rig.r.get("data/newer_r.txt").unwrap(), "new right");
    assert_eq!(rig.r.get("data/diff.txt").unwrap(), "123");
    assert!(rb.keys().all(|k| rig.r.exists(k)), "nothing was deleted");
}

#[tokio::test]
async fn custom_mode_follows_the_action_per_category() {
    let rig = Rig::new();
    mixed(&rig);
    let job = rig.job(Mode::Custom(CustomActions {
        left_only: Direction::Left,
        right_only: Direction::Left,
        left_newer: Direction::None,
        right_newer: Direction::Left,
        different: Direction::Right,
    }));
    let p = rig.plan(&job).await;
    assert_eq!(row(&p, "only_l.txt").op, Operation::DeleteLeft);
    assert_eq!(row(&p, "only_r.txt").op, Operation::CreateLeft);
    assert_eq!(row(&p, "newer_l.txt").op, Operation::Nothing);
    assert_eq!(row(&p, "newer_r.txt").op, Operation::UpdateLeft);
    assert_eq!(row(&p, "diff.txt").op, Operation::UpdateRight);
    let rep = rig.run(&job, &p).await;
    assert!(rep.is_complete(), "{:?}", rep.failed);
    assert!(!rig.l.exists("data/only_l.txt") && !rig.l.exists("data/sub"));
    assert_eq!(rig.l.get("data/only_r.txt").unwrap(), "right only!");
    assert_eq!(rig.l.get("data/gone/dir/y.txt").unwrap(), "y");
    assert_eq!(rig.l.get("data/newer_r.txt").unwrap(), "new right");
    assert_eq!(rig.l.get("data/newer_l.txt").unwrap(), "new left");
    assert_eq!(rig.r.get("data/newer_l.txt").unwrap(), "old");
    assert_eq!(rig.r.get("data/diff.txt").unwrap(), "12345");
}

#[tokio::test]
async fn two_way_first_run_deletes_nothing() {
    let rig = Rig::new();
    mixed(&rig);
    let job = rig.job(Mode::TwoWay);
    let p = rig.plan(&job).await;
    let t = *p.totals();
    assert_eq!((t.delete_left, t.delete_right, t.delete_folders_left, t.delete_folders_right), (0, 0, 0, 0));
    assert_eq!(row(&p, "only_l.txt").op, Operation::CreateRight);
    assert_eq!(row(&p, "only_r.txt").op, Operation::CreateLeft);
    assert_eq!(row(&p, "newer_l.txt").op, Operation::UpdateRight);
    assert_eq!(row(&p, "newer_r.txt").op, Operation::UpdateLeft);
    assert!(row(&p, "diff.txt").is_unresolved_conflict());
    rig.run(&job, &p).await;
    for b in [&rig.l, &rig.r] {
        assert_eq!(b.get("data/only_l.txt").unwrap(), "left only");
        assert_eq!(b.get("data/only_r.txt").unwrap(), "right only!");
        assert_eq!(b.get("data/newer_l.txt").unwrap(), "new left");
        assert_eq!(b.get("data/newer_r.txt").unwrap(), "new right");
        assert_eq!(b.get("data/gone/dir/y.txt").unwrap(), "y");
        assert_eq!(b.get("data/sub/deep/x.txt").unwrap(), "x");
    }
    // The conflict is still there, and still not resolved silently.
    assert_eq!(rig.l.get("data/diff.txt").unwrap(), "12345");
    assert_eq!(rig.r.get("data/diff.txt").unwrap(), "123");
    let again = rig.plan(&job).await;
    assert_eq!(paths(&again), vec![("diff.txt".to_string(), Operation::Nothing)]);
    assert!(again.state_rows > 0);
}

/// Both sides hold `a.txt`, `b.txt`, `d/c.txt`, synchronized two-way.
async fn synced(rig: &Rig) -> SyncJob {
    for (p, data) in [("data/a.txt", "aaaa"), ("data/b.txt", "bbbb"), ("data/d/c.txt", "cccc")] {
        rig.l.put(p, data);
    }
    let job = rig.job(Mode::TwoWay);
    rig.sync(&job).await;
    assert_eq!(rig.l.tree(), rig.r.tree());
    job
}

#[tokio::test]
async fn two_way_propagates_deletions_and_changes_both_ways() {
    let rig = Rig::new();
    let job = synced(&rig).await;
    rig.l.remove("data/a.txt");
    rig.r.remove("data/d/c.txt");
    rig.r.arc().delete(&[ls_vfs::DeleteItem::dir(vp("data/d"))]).await.pop().unwrap().unwrap();
    rig.r.put_at("data/b.txt", "changed on the right", Some(T0 + 60 * SEC));
    rig.l.put("data/new.txt", "new");
    let p = rig.plan(&job).await;
    assert_eq!(row(&p, "a.txt").op, Operation::DeleteRight);
    assert!(row(&p, "a.txt").reason.contains("Deleted on the left"));
    assert_eq!(row(&p, "d/c.txt").op, Operation::DeleteLeft);
    assert_eq!(row(&p, "d").op, Operation::DeleteLeft);
    assert_eq!(row(&p, "b.txt").op, Operation::UpdateLeft);
    assert_eq!(row(&p, "new.txt").op, Operation::CreateRight);
    rig.run(&job, &p).await;
    assert_eq!(rig.files(&rig.l), ["b.txt", "new.txt"]);
    assert_eq!(rig.files(&rig.r), ["b.txt", "new.txt"]);
    assert_eq!(rig.l.get("data/b.txt").unwrap(), "changed on the right");
    assert!(!rig.l.exists("data/d"), "the emptied folder went too");
    assert!(rig.plan(&job).await.rows().is_empty());
}

async fn conflict_rig(rule: ConflictRule) -> (Rig, SyncJob, Plan) {
    let rig = Rig::new();
    let mut job = synced(&rig).await;
    job.conflicts = rule;
    rig.l.put_at("data/a.txt", "left edit", Some(T0 + 100 * SEC));
    rig.r.put_at("data/a.txt", "right edit, later", Some(T0 + 200 * SEC));
    // Changed on one side, deleted on the other.
    rig.l.put_at("data/b.txt", "edited", Some(T0 + 100 * SEC));
    rig.r.remove("data/b.txt");
    let p = rig.plan(&job).await;
    assert!(row(&p, "a.txt").conflict && row(&p, "b.txt").conflict);
    (rig, job, p)
}

#[tokio::test]
async fn conflicts_wait_for_a_decision_by_default() {
    let (rig, job, mut p) = conflict_rig(ConflictRule::Ask).await;
    assert!(row(&p, "a.txt").is_unresolved_conflict() && row(&p, "b.txt").is_unresolved_conflict());
    assert!(row(&p, "a.txt").reason.contains("both sides"));
    assert_eq!(p.totals().unresolved_conflicts, 2);
    assert!(p.to_actions().is_empty());
    assert!(p.warnings().iter().any(|w| w.contains("2 conflict(s)")));
    let rep = rig.run(&job, &p).await;
    assert_eq!((rep.unresolved_conflicts, rep.completed), (2, 0));
    assert_eq!(rig.l.get("data/a.txt").unwrap(), "left edit");
    assert_eq!(rig.r.get("data/a.txt").unwrap(), "right edit, later");
    assert!(rig.l.exists("data/b.txt") && !rig.r.exists("data/b.txt"));
    // The user decides: left wins for a.txt, and b.txt stays deleted.
    p.set_direction(row_index(&p, "a.txt"), Direction::Right).unwrap();
    p.set_direction(row_index(&p, "b.txt"), Direction::Left).unwrap();
    assert_eq!(p.totals().unresolved_conflicts, 0);
    assert_eq!((p.totals().update_right, p.totals().delete_left), (1, 1));
    assert!(rig.run(&job, &p).await.is_complete());
    assert_eq!(rig.r.get("data/a.txt").unwrap(), "left edit");
    assert!(!rig.l.exists("data/b.txt"));
    assert!(rig.plan(&job).await.rows().is_empty());
}

#[tokio::test]
async fn conflict_rule_keep_newer() {
    let (rig, job, p) = conflict_rig(ConflictRule::KeepNewer).await;
    assert_eq!(row(&p, "a.txt").op, Operation::UpdateLeft);
    assert!(row(&p, "a.txt").reason.contains("conflict rule"));
    assert_eq!(row(&p, "b.txt").op, Operation::CreateRight, "the edited file survives the deletion");
    assert!(rig.run(&job, &p).await.is_complete());
    assert_eq!(rig.l.get("data/a.txt").unwrap(), "right edit, later");
    assert_eq!(rig.r.get("data/b.txt").unwrap(), "edited");
    assert!(rig.plan(&job).await.rows().is_empty());
}

/// Found by the model test (`tests/model.rs`, long run): the name of a kept
/// copy carries the time of the comparison to the second, and the batch runs
/// with "overwrite". A second conflict on the same file within that second
/// wrote its copy over the one kept the first time.
#[tokio::test]
async fn regression_keep_both_never_writes_over_an_earlier_conflict_copy() {
    for side_with_the_name in 0..2 {
        let (rig, job, p) = conflict_rig(ConflictRule::KeepBoth).await;
        let (left_name, right_name) = p.keep_both_names(row(&p, "a.txt"));
        let (b, name) = if side_with_the_name == 0 { (&rig.l, &left_name) } else { (&rig.r, &right_name) };
        b.put_at(&format!("data/{name}"), "kept the first time", Some(T0 + 150 * SEC));
        let rep = rig.run(&job, &p).await;
        assert!(rep.failed.is_empty(), "{:?}", rep.failed);
        assert_eq!(rep.skipped.len(), 1, "{:?}", rep.skipped);
        assert_eq!((rep.skipped[0].path.as_str(), rep.skipped[0].message.as_str()), ("a.txt", ls_sync::NAME_TAKEN));
        // Nothing of the three files was lost or replaced.
        assert_eq!(b.get(&format!("data/{name}")).unwrap(), "kept the first time");
        assert_eq!(rig.l.get("data/a.txt").unwrap(), "left edit");
        assert_eq!(rig.r.get("data/a.txt").unwrap(), "right edit, later");
        // The other row of the plan was still carried out.
        assert_eq!(rig.r.get("data/b.txt").unwrap(), "edited");
        // The conflict is still there for the next run.
        assert!(row(&rig.plan(&job).await, "a.txt").conflict);
    }
}

#[tokio::test]
async fn conflict_rule_keep_both() {
    let (rig, job, p) = conflict_rig(ConflictRule::KeepBoth).await;
    assert_eq!(row(&p, "a.txt").op, Operation::KeepBoth);
    assert_eq!(p.totals().keep_both, 1);
    let (left_name, right_name) = p.keep_both_names(row(&p, "a.txt"));
    assert_eq!(left_name, right_name);
    assert!(left_name.starts_with("a (conflict, right copy ") && left_name.ends_with(").txt"), "{left_name}");
    // The rename comes before the copies.
    let actions = p.to_actions();
    assert!(matches!(&actions[0], (PHASE_MOVES, Action::Move { from, .. }) if from.path.as_str() == "data/a.txt"));
    assert!(rig.run(&job, &p).await.is_complete());
    for b in [&rig.l, &rig.r] {
        assert_eq!(b.get("data/a.txt").unwrap(), "left edit");
        assert_eq!(b.get(&format!("data/{left_name}")).unwrap(), "right edit, later");
        assert_eq!(b.get("data/b.txt").unwrap(), "edited");
    }
    let again = rig.plan(&job).await;
    assert!(again.rows().is_empty(), "{:?}", paths(&again));
}

#[tokio::test]
async fn time_tolerance_and_one_hour_shift() {
    let rig = Rig::new();
    rig.l.put_at("data/fat.txt", "x", Some(T0));
    rig.r.put_at("data/fat.txt", "x", Some(T0 + 2 * SEC));
    rig.l.put_at("data/late.txt", "x", Some(T0));
    rig.r.put_at("data/late.txt", "x", Some(T0 + 2 * SEC + 1));
    rig.l.put_at("data/dst.txt", "x", Some(T0 + 3600 * SEC + SEC));
    rig.r.put_at("data/dst.txt", "x", Some(T0));
    rig.l.put_at("data/hour_and_more.txt", "x", Some(T0));
    rig.r.put_at("data/hour_and_more.txt", "x", Some(T0 + 3600 * SEC + 5 * SEC));
    let mut job = rig.job(Mode::Mirror);
    let c = rig.compare(&job).await;
    let found: Vec<(&str, Category)> = c.diffs.iter().map(|d| (d.display_path(), d.category)).collect();
    assert_eq!(
        found,
        [
            ("dst.txt", Category::LeftNewer),
            ("hour_and_more.txt", Category::RightNewer),
            ("late.txt", Category::RightNewer)
        ]
    );
    job.ignore_one_hour_shift = true;
    let c = rig.compare(&job).await;
    let found: Vec<&str> = c.diffs.iter().map(|d| d.display_path()).collect();
    assert_eq!(found, ["hour_and_more.txt", "late.txt"]);
    job.time_tolerance_secs = 0;
    assert_eq!(rig.compare(&job).await.diffs.len(), 4);
    assert!(times_equal(Some(5), None, 0, false), "an unknown time is not a difference");
}

#[tokio::test]
async fn compare_by_size_ignores_times() {
    let rig = Rig::new();
    rig.l.put_at("data/a.txt", "1234", Some(T0));
    rig.r.put_at("data/a.txt", "abcd", Some(T0 + 500 * SEC));
    rig.l.put("data/b.txt", "1234");
    rig.r.put("data/b.txt", "12345");
    let mut job = rig.job(Mode::Mirror);
    job.compare = CompareBy::Size;
    let c = rig.compare(&job).await;
    assert_eq!(c.diffs.len(), 1);
    assert_eq!(diff(&c, "b.txt").category, Category::Different);
}

fn content_files(rig: &Rig) {
    rig.l.put_at("data/same.bin", payload(3000, 1), Some(T0));
    rig.r.put_at("data/same.bin", payload(3000, 1), Some(T0 + 900 * SEC));
    rig.l.put("data/differs.bin", payload(3000, 2));
    rig.r.put("data/differs.bin", payload(3000, 3));
    rig.l.put("data/size.bin", payload(10, 2));
    rig.r.put("data/size.bin", payload(11, 2));
}

#[tokio::test]
async fn content_mode_uses_server_checksums() {
    let (l, r) = (MemBackend::posix("l"), MemBackend::posix("r"));
    let (lb, rb) = (Arc::new(Wrap::new(&l).checksum_api()), Arc::new(Wrap::new(&r).checksum_api()));
    let rig = Rig::with(l, r, lb, rb);
    content_files(&rig);
    let mut job = rig.job(Mode::Mirror);
    job.compare = CompareBy::Content;
    let c = rig.compare(&job).await;
    let found: Vec<(&str, Category)> = c.diffs.iter().map(|d| (d.display_path(), d.category)).collect();
    assert_eq!(found, [("differs.bin", Category::Different), ("size.bin", Category::Different)]);
    assert_eq!((c.equal_files, c.content_bytes_needed, c.content_unverified), (1, 0, 0));
    assert_eq!(rig.l.counters().bytes_read.load(Ordering::Relaxed), 0, "nothing was downloaded");
}

#[tokio::test]
async fn content_mode_says_what_a_download_would_cost_and_does_it_only_when_allowed() {
    let rig = Rig::new();
    content_files(&rig);
    let mut job = rig.job(Mode::TwoWay);
    job.compare = CompareBy::Content;
    let c = rig.compare(&job).await;
    assert_eq!(c.content_unverified, 2);
    assert_eq!(c.content_bytes_needed, 2 * 2 * 3000);
    assert_eq!(rig.l.counters().bytes_read.load(Ordering::Relaxed), 0);
    assert!(diff(&c, "same.bin").unverified && diff(&c, "differs.bin").unverified);
    assert_eq!(diff(&c, "size.bin").category, Category::Different);
    let p = plan(&c, &job);
    assert!(row(&p, "same.bin").is_unresolved_conflict(), "never copied on a guess");
    assert!(row(&p, "same.bin").reason.contains("download"));
    assert!(p.warnings().iter().any(|w| w.contains("12000 bytes")));

    let c = rig.compare_with(&job, &CompareOptions { allow_download: true, ..Default::default() }).await;
    let found: Vec<(&str, Category)> = c.diffs.iter().map(|d| (d.display_path(), d.category)).collect();
    assert_eq!(found, [("differs.bin", Category::Different), ("size.bin", Category::Different)]);
    assert_eq!((c.content_unverified, c.equal_files), (0, 1));
    assert!(c.content_bytes_downloaded >= 6000);
}

#[tokio::test]
async fn a_move_on_one_side_becomes_a_rename_on_the_other_by_file_id() {
    let (l, r) = (MemBackend::posix("l"), MemBackend::posix("r"));
    let (lb, rb) = (Arc::new(Wrap::new(&l).file_ids()), Arc::new(Wrap::new(&r).file_ids()));
    let rig = Rig::with(l, r, lb, rb);
    rig.l.put("data/a.bin", payload(5000, 7));
    rig.l.put("data/keep.txt", "k");
    let job = rig.job(Mode::TwoWay);
    rig.sync(&job).await;
    rig.l.arc().native_rename(&vp("data/a.bin"), &vp("data/moved/b.bin"), false).await.unwrap();
    let written = rig.r.counters().bytes_written.load(Ordering::Relaxed);
    let renames = rig.r.counters().renames.load(Ordering::Relaxed);

    let c = rig.compare(&job).await;
    assert_eq!(c.same_content.len(), 1);
    let mut p = plan(&c, &job);
    assert_eq!(row(&p, "moved/b.bin").op, Operation::MoveRight);
    assert_eq!(row(&p, "a.bin").op, Operation::MovedAway);
    assert_eq!((p.totals().move_right, p.totals().create_right, p.totals().delete_right), (1, 0, 0));
    let is_the_move = |a: &Action| {
        matches!(a, Action::Move { from, to, .. }
            if from.path.as_str() == "data/a.bin" && to.path.as_str() == "data/moved/b.bin")
    };
    assert!(p.to_actions().iter().any(|(ph, a)| *ph == PHASE_MOVES && is_the_move(a)));

    // Redirecting one half breaks the move apart; putting it back restores it.
    let old = row_index(&p, "a.bin");
    p.set_direction(old, Direction::None).unwrap();
    assert_eq!(row(&p, "moved/b.bin").op, Operation::CreateRight);
    assert_eq!((p.totals().move_right, p.totals().create_right), (0, 1));
    p.set_direction(old, Direction::Right).unwrap();
    assert_eq!(row(&p, "moved/b.bin").op, Operation::MoveRight);
    assert_eq!((p.totals().move_right, p.totals().create_right, p.totals().delete_right), (1, 0, 0));

    assert!(rig.run(&job, &p).await.is_complete());
    assert_eq!(rig.files(&rig.r), ["keep.txt", "moved/b.bin"]);
    assert_eq!(rig.r.counters().renames.load(Ordering::Relaxed), renames + 1);
    let sent = rig.r.counters().bytes_written.load(Ordering::Relaxed) - written;
    assert!(sent < 1000, "the 5000-byte file was not sent again (only the lock file was written): {sent}");
    assert!(rig.plan(&job).await.rows().is_empty());
}

#[tokio::test]
async fn a_move_is_recognised_by_size_and_checksum_without_any_history() {
    let (l, r) = (MemBackend::posix("l"), MemBackend::posix("r"));
    let (lb, rb) = (Arc::new(Wrap::new(&l).listed_sums()), Arc::new(Wrap::new(&r).listed_sums()));
    let rig = Rig::with(l, r, lb, rb);
    rig.l.put("data/new/name.bin", payload(4000, 5));
    rig.r.put("data/old-name.bin", payload(4000, 5));
    rig.l.put("data/other.bin", payload(4000, 6));
    rig.r.put("data/stale.bin", payload(4000, 9));
    let mut job = rig.job(Mode::Mirror);
    let p = rig.plan(&job).await;
    assert_eq!(row(&p, "new/name.bin").op, Operation::MoveRight);
    assert_eq!(row(&p, "old-name.bin").op, Operation::MovedAway);
    assert_eq!(row(&p, "other.bin").op, Operation::CreateRight);
    assert_eq!(row(&p, "stale.bin").op, Operation::DeleteRight);
    // Two-way without history copies both ways, so there is nothing to turn into a move.
    job.mode = Mode::TwoWay;
    assert_eq!(rig.plan(&job).await.totals().move_right, 0);
    job.mode = Mode::Mirror;
    job.detect_moves = false;
    assert_eq!(rig.plan(&job).await.totals().move_right, 0);
    job.detect_moves = true;
    assert!(rig.run(&job, &p).await.is_complete());
    assert_eq!(rig.r.tree(), rig.l.tree());
    assert_eq!(rig.r.counters().renames.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn filters_limit_what_is_compared_copied_and_deleted() {
    let rig = Rig::new();
    rig.l.put("data/a.txt", "a");
    rig.l.put("data/x.tmp", "tmp");
    rig.l.put("data/cache/c1.bin", "c");
    rig.l.put("data/big.bin", payload(5000, 1));
    rig.r.put("data/old.tmp", "tmp");
    rig.r.put("data/keepdir/z.tmp", "tmp");
    rig.r.put("data/gone.txt", "g");
    rig.r.put("data/emptydir/gone2.txt", "g");
    let mut job = rig.job(Mode::Mirror);
    job.filters.exclude = vec!["*.tmp".into(), "\\cache\\".into()];
    job.filters.max_size = Some(1000);
    job.guard.max_delete_percent = 0;
    let c = rig.compare(&job).await;
    assert_eq!((c.left.files, c.left.excluded), (1, 3));
    assert_eq!((c.right.files, c.right.excluded), (2, 2));
    let p = plan(&c, &job);
    assert_eq!(
        paths(&p),
        vec![
            ("a.txt".to_string(), Operation::CreateRight),
            ("emptydir".to_string(), Operation::DeleteRight),
            ("emptydir/gone2.txt".to_string(), Operation::DeleteRight),
            ("gone.txt".to_string(), Operation::DeleteRight),
            ("keepdir".to_string(), Operation::DeleteRight),
        ]
    );
    assert!(rig.run(&job, &p).await.failed.is_empty());
    assert_eq!(rig.files(&rig.r), ["a.txt", "keepdir/z.tmp", "old.tmp"], "filtered-out files stay where they are");
    assert!(!rig.r.exists("data/emptydir"));
    assert!(rig.r.exists("data/keepdir"), "a folder that still holds filtered-out files stays");

    // Include filters and date rules.
    let mut job = rig.job(Mode::Mirror);
    job.filters.include = vec!["*.bin".into()];
    job.filters.newer_than = Some(TimeRule::UnixMs(T0 - 1));
    let c = rig.compare(&job).await;
    let found: Vec<&str> = c.diffs.iter().map(|d| d.display_path()).collect();
    assert_eq!(found, ["big.bin", "cache/c1.bin"]);
    job.filters.newer_than = Some(TimeRule::UnixMs(T0 + 1));
    assert!(rig.compare(&job).await.diffs.is_empty());
}

#[tokio::test]
async fn an_unmounted_left_drive_does_not_wipe_its_mirror() {
    // The left root does not exist at all.
    let rig = Rig::new();
    rig.r.put("data/a.txt", "a");
    rig.r.put("data/b/c.txt", "c");
    let job = rig.job(Mode::Mirror);
    let p = rig.plan(&job).await;
    assert!(p.left.root_missing);
    assert_eq!(p.totals().delete_right, 2);
    let stop = p.guard(&job.guard).unwrap();
    assert!(matches!(stop, GuardStop::RootMissing { side: Side::Left, deletions: 2, .. }), "{stop:?}");
    assert!(stop.to_string().contains("not found"));
    let before = rig.r.tree();
    let err = run(&rig.engine, &job, &p, Some(&rig.state), &rig.run_opts()).await.unwrap_err();
    assert!(matches!(err, SyncError::Guard(GuardStop::RootMissing { .. })));
    assert_eq!(rig.r.tree(), before);
    let (copts, cancel) = (CompareOptions::default(), CancellationToken::new());
    let err = sync_job(&rig.engine, &job, Some(&rig.state), &copts, &rig.run_opts(), no_progress(), &cancel)
        .await
        .unwrap_err();
    assert!(matches!(err, SyncError::Guard(_)));
    assert_eq!(rig.r.tree(), before);

    // The root exists but is empty (a fresh mount point).
    rig.l.arc().mkdir(&vp("data")).await.unwrap();
    let p = rig.plan(&job).await;
    assert!(p.left.root_empty && !p.left.root_missing);
    assert!(matches!(p.guard(&job.guard), Some(GuardStop::RootEmpty { side: Side::Left, .. })));

    // Only an explicit confirmation gets past the guard.
    let opts = RunOptions { override_guard: true, ..rig.run_opts() };
    run(&rig.engine, &job, &p, Some(&rig.state), &opts).await.unwrap();
    assert!(rig.files(&rig.r).is_empty());
}

#[tokio::test]
async fn an_empty_side_is_fine_on_a_first_run_but_not_after_a_sync() {
    let rig = Rig::new();
    rig.l.put("data/a.txt", "a");
    rig.l.put("data/b.txt", "b");
    let job = rig.job(Mode::TwoWay);
    let p = rig.plan(&job).await;
    assert!(p.right.root_missing);
    assert!(p.guard(&job.guard).is_none(), "filling an empty folder deletes nothing");
    rig.run(&job, &p).await;
    assert_eq!(rig.files(&rig.r), ["a.txt", "b.txt"]);
    // The right side disappears: two-way would now propagate "deletions" to the left.
    rig.r.remove("data/a.txt");
    rig.r.remove("data/b.txt");
    rig.r.arc().delete(&[ls_vfs::DeleteItem::dir(vp("data"))]).await.pop().unwrap().unwrap();
    let p = rig.plan(&job).await;
    assert_eq!(p.totals().delete_left, 2);
    assert!(matches!(p.guard(&job.guard), Some(GuardStop::RootMissing { side: Side::Right, .. })));
    // Update never deletes, but a vanished root after earlier syncs is still worth a question.
    let update = rig.job(Mode::Update);
    let p = rig.plan(&update).await;
    assert_eq!(p.totals().delete_left + p.totals().delete_right, 0);
    assert!(p.guard(&update.guard).is_some());
}

#[tokio::test]
async fn deletion_limits() {
    let rig = Rig::new();
    rig.l.put("data/a.txt", "a");
    for n in ["a", "b", "c"] {
        rig.r.put(&format!("data/{n}.txt"), n.to_string());
    }
    let mut job = rig.job(Mode::Mirror);
    let mut p = rig.plan(&job).await;
    assert_eq!(
        p.guard(&job.guard),
        Some(GuardStop::TooLargeShare { side: Side::Right, deletions: 2, files: 3, limit_percent: 50 })
    );
    job.guard.max_delete_percent = 0;
    assert_eq!(p.guard(&job.guard), None);
    job.guard.max_delete_count = 1;
    assert_eq!(p.guard(&job.guard), Some(GuardStop::TooManyDeletions { deletions: 2, limit: 1 }));
    // Keeping one of the files brings the plan under the limits again.
    job.guard = GuardLimits::default();
    p.set_direction(row_index(&p, "b.txt"), Direction::None).unwrap();
    assert_eq!(p.totals().delete_right, 1);
    assert_eq!(p.guard(&job.guard), None);
    assert!(GuardStop::TooManyDeletions { deletions: 2000, limit: 1000 }.to_string().contains("2000 files"));
}

#[tokio::test]
async fn nothing_under_an_unreadable_folder_is_touched() {
    let (l, r) = (MemBackend::posix("l"), MemBackend::posix("r"));
    let lw = Arc::new(Wrap::new(&l));
    let rig = Rig::with(l, r.clone(), lw.clone(), r.arc());
    rig.l.put("data/locked/a.txt", "a");
    rig.l.put("data/ok.txt", "ok");
    rig.r.put("data/locked/a.txt", "a");
    rig.r.put("data/locked/b.txt", "would look deleted");
    rig.r.put("data/ok.txt", "ok");
    rig.r.put("data/extra.txt", "extra");
    lw.deny("data/locked");
    let mut job = rig.job(Mode::Mirror);
    let c = rig.compare(&job).await;
    assert_eq!(c.left.unreadable.len(), 1);
    assert_eq!(c.left.unreadable[0].path, "locked");
    assert!(c.left.unreadable[0].error.contains("denied"));
    let p = plan(&c, &job);
    for path in ["locked/a.txt", "locked/b.txt"] {
        let r = row(&p, path);
        assert_eq!((r.op, r.diff.blocked), (Operation::Nothing, Some(Blocked::UnreadableFolder)), "{path}");
        assert!(r.reason.contains("could not be read"));
    }
    assert_eq!(row(&p, "extra.txt").op, Operation::DeleteRight);
    assert_eq!((p.totals().delete_right, p.totals().blocked), (1, 2));
    assert!(p.warnings().iter().any(|w| w.contains("locked") && w.contains("could not be read")));
    let mut p2 = p.clone();
    assert!(p2.set_direction(row_index(&p2, "locked/b.txt"), Direction::Right).is_err(), "not even by hand");
    let rep = rig.run(&job, &p).await;
    assert!(rep.failed.is_empty());
    assert!(!rep.is_complete() && rep.unreadable == 1, "a folder nobody could read is not a finished run");
    assert_eq!(rig.files(&rig.r), ["locked/a.txt", "locked/b.txt", "ok.txt"]);

    // Two-way after a full sync: an unreadable folder must not look like a deletion.
    lw.allow_all();
    job.mode = Mode::TwoWay;
    rig.sync(&job).await;
    lw.deny("data/locked");
    let p = rig.plan(&job).await;
    assert_eq!(p.totals().operations(), 0, "{:?}", paths(&p));
    assert_eq!(p.totals().blocked, 2);
    rig.run(&job, &p).await;
    assert!(rig.r.exists("data/locked/b.txt"));
    lw.allow_all();
    assert!(rig.plan(&job).await.rows().is_empty(), "the remembered state survived");
}

/// One refused listing used to take the whole folder out of the run, which still counted as complete.
#[tokio::test]
async fn regression_a_listing_that_fails_for_a_moment_is_repeated() {
    let rig = Rig::new();
    rig.l.put("data/sub/a.txt", "a");
    rig.l.put("data/sub/b.txt", "b");
    let job = rig.job(Mode::TwoWay);
    rig.sync(&job).await;
    rig.l.remove("data/sub/a.txt");
    rig.r.faults(|f| f.fail_lists = 2);
    let c = rig.compare(&job).await;
    assert_eq!(c.right.unreadable.len(), 0);
    assert!(rig.run(&job, &plan(&c, &job)).await.is_complete());
    assert_eq!(rig.files(&rig.r), ["sub/b.txt"]);
}

/// A file that could not be read back after it was copied was left out of the record. Deleting it on
/// one side then brought it back from the other.
#[tokio::test]
async fn regression_a_failed_look_at_a_copied_file_does_not_bring_it_back_later() {
    let rig = Rig::new();
    rig.l.put("data/a.txt", "a");
    rig.l.put("data/keep.txt", "keep");
    let job = rig.job(Mode::TwoWay);
    let c = rig.compare(&job).await;
    let p = plan(&c, &job);
    rig.r.faults(|f| f.fail_stats = 2);
    assert!(rig.run(&job, &p).await.is_complete());
    let pair = rig.state.pair_id(&job.pairs[0], false).unwrap();
    assert_eq!(rig.state.rows(pair).unwrap().len(), 2);
    rig.l.remove("data/a.txt");
    rig.sync(&job).await;
    assert!(!rig.l.exists("data/a.txt") && !rig.r.exists("data/a.txt"));
}

/// The names in a versions folder used to carry the time to the second, so the
/// second of two runs within one second replaced the version made by the first.
#[tokio::test]
async fn regression_two_versions_within_one_second_are_both_kept() {
    let rig = Rig::new();
    let mut job = rig.job(Mode::Mirror);
    job.deleted = DeletionPolicy::Versioning { folder: at("r", "data/.versions"), keep: Retention::default() };
    rig.r.put("data/a.txt", "first");
    for (ms, text) in [(T0 + 100, "second, longer"), (T0 + 400, "third, longer still")] {
        rig.l.put_at("data/a.txt", text, Some(T0 + 50 * SEC + ms));
        let c = rig.compare_with(&job, &CompareOptions { now_ms: Some(ms), ..Default::default() }).await;
        assert!(rig.run(&job, &plan(&c, &job)).await.is_complete());
    }
    assert_eq!(rig.r.get("data/.versions/a (2023-11-14 22.13.20.100).txt").unwrap(), "first");
    assert_eq!(rig.r.get("data/.versions/a (2023-11-14 22.13.20.400).txt").unwrap(), "second, longer");
}

#[tokio::test]
async fn versioning_sets_old_data_aside_before_it_is_replaced() {
    let rig = Rig::new();
    rig.l.put_at("data/keep.txt", "new content", Some(T0 + 50 * SEC));
    rig.r.put("data/keep.txt", "old content");
    rig.r.put("data/sub/gone.txt", "deleted content");
    rig.l.put("data/z.txt", "z");
    rig.r.put("data/z.txt", "z");
    let mut job = rig.job(Mode::Mirror);
    job.deleted = DeletionPolicy::Versioning { folder: at("r", "data/.versions"), keep: Retention::default() };
    let c = rig.compare_with(&job, &CompareOptions { now_ms: Some(T0), ..Default::default() }).await;
    let p = plan(&c, &job);
    let actions = p.to_actions();
    let kinds: Vec<(i32, &str)> = actions
        .iter()
        .map(|(ph, a)| {
            let kind = match a {
                Action::Move { .. } => "move",
                Action::Copy { .. } => "copy",
                Action::Delete { is_dir: true, .. } => "rmdir",
                Action::Delete { .. } => "delete",
                Action::Mkdir(_) => "mkdir",
            };
            (*ph, kind)
        })
        .collect();
    assert_eq!(kinds, [(1, "move"), (1, "move"), (3, "rmdir"), (PHASE_COPIES, "copy")], "no plain file deletion");
    assert_eq!(p.totals().delete_right, 1, "a file moved to the versions folder still counts as a deletion");
    assert!(rig.run(&job, &p).await.is_complete());
    assert_eq!(rig.r.get("data/keep.txt").unwrap(), "new content");
    assert_eq!(rig.r.get("data/.versions/keep (2023-11-14 22.13.20.000).txt").unwrap(), "old content");
    assert_eq!(rig.r.get("data/.versions/sub/gone (2023-11-14 22.13.20.000).txt").unwrap(), "deleted content");
    assert!(!rig.r.exists("data/sub"));
    // The versions folder inside the root is not part of the comparison.
    let again = rig.plan(&job).await;
    assert!(again.rows().is_empty(), "{:?}", paths(&again));
}

#[tokio::test]
async fn retention_rules_prune_old_versions() {
    let now = 1_800_000_000_000i64; // 2027-01-15 08:00 UTC
    let names = [
        "a (2027-01-10 10.00.00).txt",
        "a (2027-01-12 10.00.00).txt",
        "a (2027-01-14 10.00.00).txt",
        "sub/b (2020-01-01 00.00.00)",
        "not a version.txt",
        "a (bogus).txt",
    ];
    let prune = |keep: Retention| versions_to_prune(names, &keep, now);
    assert!(prune(Retention::default()).is_empty());
    assert_eq!(prune(Retention { max_count: Some(2), ..Default::default() }), ["a (2027-01-10 10.00.00).txt"]);
    let aged = Retention { max_age_days: Some(2), ..Default::default() };
    assert_eq!(
        prune(aged),
        ["a (2027-01-10 10.00.00).txt", "a (2027-01-12 10.00.00).txt", "sub/b (2020-01-01 00.00.00)"]
    );
    let floor = Retention { max_age_days: Some(2), min_count: Some(2), ..Default::default() };
    assert_eq!(prune(floor), ["a (2027-01-10 10.00.00).txt"], "the newest two always stay");

    // Through the engine, after a run.
    let rig = Rig::new();
    for n in names {
        rig.r.put(&format!("versions/{n}"), "old");
    }
    rig.l.put("data/x.txt", "x");
    let mut job = rig.job(Mode::Mirror);
    let keep = Retention { max_count: Some(1), ..Default::default() };
    job.deleted = DeletionPolicy::Versioning { folder: at("r", "versions"), keep };
    let rep = rig.sync(&job).await;
    assert_eq!(rep.versions_pruned, 2);
    assert!(rig.r.exists("versions/a (2027-01-14 10.00.00).txt"));
    assert!(!rig.r.exists("versions/a (2027-01-12 10.00.00).txt"));
    assert!(rig.r.exists("versions/not a version.txt"));
}

#[tokio::test]
async fn state_is_recorded_only_for_items_that_completed() {
    let rig = Rig::new();
    rig.l.put("data/a.txt", "aaa");
    rig.l.put("data/b.txt", "bbb");
    let job = rig.job(Mode::TwoWay);
    let p = rig.plan(&job).await;
    rig.r.faults(|f| {
        f.fail_writes = 1;
        f.kind = Some(ErrorKind::PermissionDenied);
    });
    let rep = rig.run(&job, &p).await;
    assert_eq!((rep.completed, rep.failed.len()), (1, 1), "{:?}", rep.failed);
    assert!(!rep.is_complete());
    let pair = rig.state.pair_id(&job.pairs[0], false).unwrap();
    let rows = rig.state.rows(pair).unwrap();
    assert_eq!(rows.len(), 1, "only the copy that arrived is remembered");
    let (done, failed) = if rows[0].path == "a.txt" { ("a.txt", "b.txt") } else { ("b.txt", "a.txt") };
    assert_eq!(rep.failed[0].path, failed);
    assert!(rig.r.exists(&format!("data/{done}")) && !rig.r.exists(&format!("data/{failed}")));
    assert_eq!(rig.state.last_sync_ms(&job.pairs[0]).unwrap(), None);
    // Had the failed file been remembered, it would now look "deleted on the right".
    let p = rig.plan(&job).await;
    assert_eq!(paths(&p), vec![(failed.to_string(), Operation::CreateRight)]);
    assert!(rig.run(&job, &p).await.is_complete());
    assert_eq!(rig.l.tree(), rig.r.tree());
    assert_eq!(rig.state.rows(pair).unwrap().len(), 2);
    assert!(rig.state.last_sync_ms(&job.pairs[0]).unwrap().is_some());
}

#[tokio::test]
async fn items_that_changed_after_the_preview_are_left_alone() {
    let rig = Rig::new();
    let job = synced(&rig).await;
    rig.l.remove("data/a.txt");
    rig.l.put_at("data/b.txt", "edit one", Some(T0 + 10 * SEC));
    let p = rig.plan(&job).await;
    assert_eq!(row(&p, "a.txt").op, Operation::DeleteRight);
    assert_eq!(row(&p, "b.txt").op, Operation::UpdateRight);
    // While the user looks at the preview, the right copy changes.
    rig.r.put_at("data/a.txt", "edited meanwhile", Some(T0 + 20 * SEC));
    let rep = rig.run(&job, &p).await;
    assert_eq!(rep.skipped.len(), 1);
    assert_eq!(rep.skipped[0].path, "a.txt");
    assert!(rep.skipped[0].message.contains("changed after the preview"));
    assert_eq!(rig.r.get("data/a.txt").unwrap(), "edited meanwhile", "not deleted");
    assert_eq!(rig.r.get("data/b.txt").unwrap(), "edit one");
    // The next comparison sees the truth: edited on the right, deleted on the left.
    let p = rig.plan(&job).await;
    assert!(row(&p, "a.txt").is_unresolved_conflict());
}

#[tokio::test]
async fn locks_keep_two_instances_apart() {
    let rig = Rig::new();
    rig.l.put("data/a.txt", "a");
    rig.r.put("data/z.txt", "z");
    let job = rig.job(Mode::TwoWay);
    let p = rig.plan(&job).await;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64;
    let other = |heartbeat: i64| {
        let info = LockInfo {
            owner: "Lumiere Sync on OTHER-PC".into(),
            token: "t".into(),
            acquired_ms: heartbeat,
            heartbeat_ms: heartbeat,
        };
        serde_json::to_vec(&info).unwrap()
    };
    rig.r.put(&format!("data/{LOCK_FILE_NAME}"), other(now));
    let err = run(&rig.engine, &job, &p, Some(&rig.state), &rig.run_opts()).await.unwrap_err();
    let SyncError::Locked(held) = &err else { panic!("{err:?}") };
    assert_eq!(held.owner, "Lumiere Sync on OTHER-PC");
    assert!(err.to_string().contains("OTHER-PC") && err.to_string().contains("r:data"));
    assert!(!rig.r.exists("data/a.txt"), "nothing ran");
    assert!(!rig.l.exists(&format!("data/{LOCK_FILE_NAME}")), "the lock taken first was given back");

    // A lock whose owner stopped responding is taken over.
    rig.r.put(&format!("data/{LOCK_FILE_NAME}"), other(now - 10 * 60 * SEC));
    assert!(rig.run(&job, &p).await.is_complete());
    assert_eq!(rig.files(&rig.l), ["a.txt", "z.txt"]);
    assert_eq!(rig.files(&rig.r), ["a.txt", "z.txt"], "lock files are removed afterwards and never synchronized");
    assert!(rig.plan(&job).await.rows().is_empty());
}

#[tokio::test]
async fn lock_lifecycle_and_read_only_roots() {
    let (l, r) = (MemBackend::posix("l"), MemBackend::posix("r"));
    l.put("data/a.txt", "a");
    let lb = l.arc();
    let rb: ls_vfs::DynBackend = Arc::new(Wrap::new(&r).caps(|c| c.writable = false));
    let dir = tempfile::tempdir().unwrap();
    let (ll, rl) = (at("l", "data"), at("r", "data"));
    let targets = [
        LockTarget { backend: &lb, location: &ll, root_exists: true },
        LockTarget { backend: &rb, location: &rl, root_exists: true },
    ];
    let opts = |owner: &str, now: i64| LockOptions {
        owner: owner.into(),
        state_dir: Some(dir.path().to_path_buf()),
        now_ms: Some(now),
        ..Default::default()
    };
    let lock_file = format!("data/{LOCK_FILE_NAME}");
    let mut first = SyncLock::acquire(&targets, &opts("first", 1_000_000)).await.unwrap();
    assert_eq!(first.held(), 2);
    assert!(l.exists(&lock_file));
    assert!(r.paths().is_empty(), "a read-only side is locked in the state folder instead");
    assert_eq!(std::fs::read_dir(dir.path().join("locks")).unwrap().count(), 1);
    let err = SyncLock::acquire(&targets, &opts("second", 1_050_000)).await.err().unwrap();
    assert!(matches!(&err, SyncError::Locked(h) if h.owner == "first" && h.since_ms == 1_000_000));
    // The heartbeat keeps it alive past the stale limit ...
    first.heartbeat(Some(1_100_000)).await;
    assert!(SyncLock::acquire(&targets, &opts("second", 1_200_000)).await.is_err());
    // ... and without one it is taken over.
    let mut second = SyncLock::acquire(&targets, &opts("second", 1_300_000)).await.unwrap();
    first.release().await;
    assert!(l.exists(&lock_file), "releasing a lost lock does not remove the new owner's");
    second.release().await;
    assert!(!l.exists(&lock_file));
    assert_eq!(std::fs::read_dir(dir.path().join("locks")).unwrap().count(), 0);
}

#[tokio::test]
async fn letter_case_and_illegal_names() {
    let (l, r) = (MemBackend::posix("l"), MemBackend::posix("r"));
    let rb = Arc::new(Wrap::new(&r).caps(|c| {
        c.case_insensitive = true;
        c.name_rules = NameRules::Windows;
    }));
    let rig = Rig::with(l.clone(), r, l.arc(), rb);
    rig.l.put("data/Photo.JPG", "p");
    rig.r.put("data/photo.jpg", "p");
    rig.l.put("data/Docs/new.txt", "n");
    rig.r.put("data/docs/old.txt", "o");
    rig.l.put("data/Readme.md", "1");
    rig.l.put("data/README.md", "2");
    rig.l.put("data/a:b.txt", "colon");
    rig.l.put("data/q?.txt", "q");
    rig.r.put("data/q？.txt", "q");
    let mut job = rig.job(Mode::Mirror);
    job.guard.max_delete_percent = 0;
    let c = rig.compare(&job).await;
    assert!(c.fold_case);
    assert_eq!(c.equal_files, 2, "Photo.JPG / photo.jpg and q?.txt / its substituted twin");
    let d = diff(&c, "Docs/new.txt");
    assert_eq!(d.rel(Side::Right), "docs/new.txt", "the existing folder's spelling is reused");
    assert_eq!(diff(&c, "docs/old.txt").category, Category::RightOnly);
    let clash: Vec<&Diff> = c.diffs.iter().filter(|d| d.blocked == Some(Blocked::NameCollision)).collect();
    assert_eq!(clash.len(), 2);
    let colon = diff(&c, "a:b.txt");
    assert_eq!(colon.rel(Side::Right), "a：b.txt");
    assert!(colon.renamed_for_target);
    let p = plan(&c, &job);
    assert!(p.warnings().iter().any(|w| w.contains("Look-alike")));
    let mut p2 = p.clone();
    assert!(rig.run(&job, &p).await.failed.is_empty());
    assert_eq!(rig.r.get("data/a：b.txt").unwrap(), "colon");
    assert_eq!(rig.r.get("data/docs/new.txt").unwrap(), "n");
    assert!(!rig.r.exists("data/Docs") && !rig.r.exists("data/docs/old.txt"));
    assert!(p2.set_direction(row_index(&p2, "Readme.md"), Direction::Right).is_err());
    let again = rig.compare(&job).await;
    assert!(again.diffs.iter().all(|d| d.blocked.is_some()), "only the name clash is left");

    // With substitution off the file is reported and left alone.
    rig.r.remove("data/a：b.txt");
    job.substitute_illegal_names = false;
    let p = rig.plan(&job).await;
    assert_eq!(row(&p, "a:b.txt").diff.blocked, Some(Blocked::IllegalName));
    assert_eq!(row(&p, "a:b.txt").op, Operation::Nothing);
}

#[tokio::test]
async fn a_file_and_a_folder_with_the_same_name_block_each_other() {
    let rig = Rig::new();
    rig.l.put("data/x", "a file");
    rig.r.put("data/x/y.txt", "inside a folder");
    rig.l.put("data/ok.txt", "ok");
    let job = rig.job(Mode::Mirror);
    let p = rig.plan(&job).await;
    assert_eq!(row(&p, "x").diff.blocked, Some(Blocked::FileVersusFolder));
    assert_eq!(row(&p, "x").category(), Category::Conflict);
    assert_eq!(row(&p, "x/y.txt").diff.blocked, Some(Blocked::InsideFileVersusFolder));
    assert_eq!(p.totals().operations(), 1);
    assert!(rig.run(&job, &p).await.is_complete());
    assert_eq!(rig.r.get("data/x/y.txt").unwrap(), "inside a folder");
}

#[tokio::test]
async fn an_object_store_can_be_the_mirror() {
    let rig = Rig::of(MemBackend::posix("l"), MemBackend::object_store("r"));
    rig.l.put("data/a/b/c.txt", "c");
    rig.l.put("data/top.txt", "t");
    rig.l.arc().mkdir(&vp("data/empty")).await.unwrap();
    rig.r.put("data/stale/old.txt", "o");
    let mut job = rig.job(Mode::Mirror);
    job.guard.max_delete_percent = 0;
    let p = rig.plan(&job).await;
    let actions = p.to_actions();
    let mkdirs: Vec<&str> = actions
        .iter()
        .filter_map(|(_, a)| if let Action::Mkdir(l) = a { Some(l.path.as_str()) } else { None })
        .collect();
    assert_eq!(mkdirs, ["data/empty"], "folders that receive files need no marker");
    assert!(p.warnings().iter().any(|w| w.contains("no recycle bin")));
    assert!(rig.run(&job, &p).await.failed.is_empty());
    assert_eq!(rig.r.tree(), rig.l.tree());
    assert!(rig.rb.stat(&vp("data/empty")).await.unwrap().is_dir());
    let again = rig.plan(&job).await;
    assert!(again.rows().is_empty(), "{:?}", paths(&again));
    // And two-way on top of it.
    job.mode = Mode::TwoWay;
    rig.r.remove("data/top.txt");
    rig.r.put("data/from-the-store.txt", "s");
    rig.sync(&job).await;
    assert_eq!(rig.files(&rig.l), ["a/b/c.txt", "from-the-store.txt"]);
}

#[tokio::test]
async fn a_side_that_cannot_keep_times_is_not_copied_again_every_run() {
    let rig = Rig::new();
    rig.l.put_at("data/a.txt", "a", Some(T0));
    let job = rig.job(Mode::Mirror);
    rig.sync(&job).await;
    // A side that cannot keep modification times stamps the copy with its own
    // clock; the run reads that time back and remembers it.
    rig.rb.set_mtime(&vp("data/a.txt"), T0 + 5_000_000).await.unwrap();
    let pair = rig.state.pair_id(&job.pairs[0], false).unwrap();
    let mut remembered = rig.state.get(pair, "a.txt").unwrap().unwrap();
    remembered.right.mtime_ms = Some(T0 + 5_000_000);
    rig.state.apply(pair, [remembered].iter(), std::iter::empty()).unwrap();
    let bare = compare_bare(&rig, &job, None).await;
    assert_eq!(diff(&bare, "a.txt").category, Category::RightNewer, "by the clocks alone it looks changed");
    let again = rig.plan(&job).await;
    assert!(again.rows().is_empty(), "unchanged on both sides since the last synchronization: {:?}", paths(&again));
    // A real change on either side is still seen.
    rig.l.put_at("data/a.txt", "b", Some(T0 + 1000));
    assert_eq!(row(&rig.plan(&job).await, "a.txt").op, Operation::UpdateRight);
}

#[tokio::test]
async fn the_state_can_live_beside_the_data() {
    let rig = Rig::new();
    let mut job = synced(&rig).await;
    job.state_beside_data = true;
    rig.sync(&job).await;
    assert!(rig.l.exists(&format!("data/{STATE_FILE_NAME}")));
    assert!(!rig.r.exists(&format!("data/{STATE_FILE_NAME}")), "the state file is not synchronized");
    // Another computer (a fresh local database) picks the state up from the folder.
    rig.r.remove("data/a.txt");
    let fresh = StateDb::open_in_memory().unwrap();
    let c = compare_bare(&rig, &job, Some(&fresh)).await;
    assert_eq!(c.state_rows, 4);
    let p = plan(&c, &job);
    assert_eq!(paths(&p), vec![("a.txt".to_string(), Operation::DeleteLeft)]);
    // Without it the same situation is a first run: the file comes back instead.
    job.state_beside_data = false;
    let c = compare_bare(&rig, &job, Some(&StateDb::open_in_memory().unwrap())).await;
    assert_eq!(paths(&plan(&c, &job)), vec![("a.txt".to_string(), Operation::CreateRight)]);
}

#[tokio::test]
async fn dry_run_changes_nothing_and_sync_job_does_it_all() {
    let rig = Rig::new();
    mixed(&rig);
    let mut job = rig.job(Mode::Mirror);
    job.pairs.push(FolderPair::new(at("l", "second"), at("r", "second")));
    rig.l.put("second/s.txt", "s");
    let (lb, rb) = (rig.l.tree(), rig.r.tree());
    let (copts, cancel) = (CompareOptions::default(), CancellationToken::new());
    let seen = std::sync::atomic::AtomicU64::new(0);
    let progress = |p: &ScanProgress| {
        seen.fetch_max(p.left_entries + p.right_entries, Ordering::Relaxed);
    };
    let sums = dry_run(&rig.engine, &job, Some(&rig.state), &copts, &progress, &cancel).await.unwrap();
    assert_eq!(sums.len(), 2);
    assert_eq!((sums[0].totals.create_right, sums[0].totals.update_right, sums[0].totals.delete_right), (2, 3, 2));
    assert_eq!((sums[0].equal_files, sums[0].guard.clone()), (1, None));
    assert_eq!(sums[1].totals.create_right, 1);
    assert!(seen.load(Ordering::Relaxed) > 0);
    assert_eq!((rig.l.tree(), rig.r.tree()), (lb, rb));
    let pair = rig.state.pair_id(&job.pairs[0], false).unwrap();
    assert_eq!(rig.state.count(pair).unwrap(), 0, "a dry run remembers nothing");

    let reports =
        sync_job(&rig.engine, &job, Some(&rig.state), &copts, &rig.run_opts(), no_progress(), &cancel).await.unwrap();
    assert_eq!(reports.len(), 2);
    assert!(reports.iter().all(|r| r.is_complete()));
    assert_eq!(rig.r.tree(), rig.l.tree());

    // A cancelled token stops the scan.
    cancel.cancel();
    let err = dry_run(&rig.engine, &job, None, &copts, no_progress(), &cancel).await.unwrap_err();
    assert!(matches!(err, SyncError::Cancelled));
}

#[tokio::test]
async fn changing_a_direction_updates_the_totals() {
    let rig = Rig::new();
    mixed(&rig);
    let job = rig.job(Mode::Mirror);
    let mut p = rig.plan(&job).await;
    let before = *p.totals();
    let i = row_index(&p, "only_r.txt");
    p.set_direction(i, Direction::Left).unwrap();
    assert_eq!(p.rows()[i].op, Operation::CreateLeft);
    assert_eq!(p.rows()[i].reason, "Chosen by you.");
    let t = *p.totals();
    assert_eq!((t.delete_right, t.create_left, t.bytes_to_left), (before.delete_right - 1, 1, 11));
    assert_eq!(t.bytes_deleted_right, before.bytes_deleted_right - 11);
    p.set_direction(i, Direction::None).unwrap();
    assert_eq!((p.totals().create_left, p.totals().left_alone), (0, 1));
    p.set_direction(i, Direction::Right).unwrap();
    assert_eq!(*p.totals(), before);
    assert!(p.set_direction(i, Direction::Both).is_err(), "both copies need two copies");
    assert!(p.set_direction(9999, Direction::Left).is_err());
    let j = row_index(&p, "diff.txt");
    p.set_direction(j, Direction::Both).unwrap();
    assert_eq!((p.totals().keep_both, p.totals().update_right), (1, before.update_right - 1));
    p.set_all(Direction::None);
    assert_eq!(p.totals().operations(), 0);
    assert!(p.is_empty() && p.to_actions().is_empty());
}

/// SYNC-6: the engine itself looks again right before each action, so a file
/// edited while a long batch runs is never overwritten or deleted. `recheck`
/// is off here, which leaves only the engine's own check.
#[tokio::test]
async fn files_edited_while_the_batch_runs_are_left_alone() {
    for versions in [false, true] {
        let rig = Rig::new();
        rig.r.caps_mut(|c| c.trash = true);
        for f in ["changed.txt", "same.txt"] {
            rig.l.put(&format!("data/{f}"), "new text");
            rig.r.put(&format!("data/{f}"), "old");
        }
        rig.l.put("data/fresh.txt", "fresh");
        rig.l.put("data/fresh2.txt", "fresh");
        rig.l.put("data/source.txt", "source");
        for f in ["gone.txt", "gone2.txt", "dir/a.txt"] {
            rig.r.put(&format!("data/{f}"), "x");
        }
        let mut job = rig.job(Mode::Mirror);
        if versions {
            job.deleted = DeletionPolicy::Versioning { folder: at("r", "old"), keep: Retention::default() };
        }
        let p = rig.plan(&job).await;
        // Someone works on these after the preview.
        rig.r.put("data/changed.txt", "precious");
        rig.r.put("data/fresh.txt", "precious");
        rig.r.put("data/gone.txt", "precious");
        rig.r.put("data/dir/new.txt", "precious");
        rig.l.put("data/source.txt", "half-writ");

        let opts = RunOptions { recheck: false, override_guard: true, ..rig.run_opts() };
        let rep = run(&rig.engine, &job, &p, Some(&rig.state), &opts).await.unwrap();
        for f in ["changed.txt", "fresh.txt", "gone.txt", "dir/new.txt"] {
            assert_eq!(rig.r.get(&format!("data/{f}")).as_deref(), Some(&b"precious"[..]), "{f}, versions {versions}");
        }
        assert!(rep.failed.is_empty(), "{:?}", rep.failed);
        let mut skipped: Vec<_> = rep.skipped.iter().map(|s| s.path.as_str()).collect();
        skipped.sort_unstable();
        assert_eq!(skipped, ["changed.txt", "dir", "fresh.txt", "gone.txt", "source.txt"], "versions {versions}");
        assert!(!rig.r.exists("data/source.txt"));
        // Everything nobody touched was carried out.
        assert_eq!(rig.r.get("data/same.txt").unwrap(), "new text");
        assert_eq!(rig.r.get("data/fresh2.txt").unwrap(), "fresh");
        assert!(!rig.r.exists("data/gone2.txt") && !rig.r.exists("data/dir/a.txt"));
        // The next run includes the rest.
        let p = rig.plan(&job).await;
        let opts = RunOptions { override_guard: true, ..rig.run_opts() };
        assert!(run(&rig.engine, &job, &p, Some(&rig.state), &opts).await.unwrap().is_complete());
        assert!(rig.plan(&job).await.rows().is_empty());
    }
}

/// Two remotes can be one account under two names. Their folders overlap although the names differ.
#[tokio::test]
async fn folders_that_overlap_through_two_remotes_are_refused() {
    let m = MemBackend::posix("same");
    m.put("data/sub/a.txt", vec![1u8; 10]);
    let dir = tempfile::tempdir().unwrap();
    let resolver = ls_engine::MapResolver::new().with("one", m.arc()).with("two", m.arc());
    let journal = ls_engine::Journal::open(&dir.path().join("j.sqlite")).unwrap();
    let engine = ls_engine::Engine::open(journal, std::sync::Arc::new(resolver), Default::default()).unwrap();
    let (opts, cancel) = (CompareOptions::default(), tokio_util::sync::CancellationToken::new());
    for (l, r, refused) in
        [("data", "data/sub", true), ("data/sub", "data", true), ("data", "data", true), ("data", "other", false)]
    {
        let job = SyncJob::new("pair", at("one", l), at("two", r), Mode::Mirror);
        job.validate().unwrap();
        let planned = dry_run(&engine, &job, None, &opts, &|_| {}, &cancel).await;
        assert_eq!(planned.as_ref().is_err_and(|e| e.to_string().contains("overlap")), refused, "{l} and {r}");
    }
}
