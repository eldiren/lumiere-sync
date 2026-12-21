//! Turning a comparison into a reviewable plan (SYNC-1, SYNC-5..11).

use crate::compare::{Baseline, Category, Comparison, Diff, SideInfo, times_equal};
use crate::error::{Result, SyncError};
use crate::guard::{GuardLimits, GuardStop};
use crate::model::{CompareBy, ConflictRule, DeletionPolicy, Direction, FolderPair, Mode, Side, SyncJob};
use crate::state::StateRow;
use crate::time::stamp;
use ls_engine::{Action, Expected, Location, Seen, Target};
use ls_vfs::VPath;
use serde::Serialize;
use std::collections::{HashMap, HashSet};

/// Batch phases, in the order SYNC-7 asks for.
pub const PHASE_MOVES: i32 = 1;
pub const PHASE_DELETE_FILES: i32 = 2;
pub const PHASE_DELETE_FOLDERS: i32 = 3;
pub const PHASE_CREATE_FOLDERS: i32 = 4;
pub const PHASE_COPIES: i32 = 5;

/// What a plan row will do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Operation {
    Nothing,
    /// Copy a file (or create a folder) that the side does not have yet.
    CreateLeft,
    CreateRight,
    /// Replace the side's copy with the other side's.
    UpdateLeft,
    UpdateRight,
    DeleteLeft,
    DeleteRight,
    /// SYNC-5: rename the side's existing copy to this row's path instead of
    /// copying it again. The row of the old name is [`Operation::MovedAway`].
    MoveLeft,
    MoveRight,
    /// The old name of a detected move; handled by its partner row.
    MovedAway,
    /// SYNC-11: rename the right copy and keep both files on both sides.
    KeepBoth,
}

impl Operation {
    pub fn label(self) -> &'static str {
        match self {
            Operation::Nothing => "Do nothing",
            Operation::CreateLeft => "Copy to the left",
            Operation::CreateRight => "Copy to the right",
            Operation::UpdateLeft => "Replace the left copy",
            Operation::UpdateRight => "Replace the right copy",
            Operation::DeleteLeft => "Delete on the left",
            Operation::DeleteRight => "Delete on the right",
            Operation::MoveLeft => "Move on the left",
            Operation::MoveRight => "Move on the right",
            Operation::MovedAway => "Moved",
            Operation::KeepBoth => "Keep both",
        }
    }
}

/// One difference and what will be done about it.
#[derive(Debug, Clone, Serialize)]
pub struct PlanRow {
    pub diff: Diff,
    pub direction: Direction,
    pub op: Operation,
    /// Why this is proposed, in plain language.
    pub reason: &'static str,
    /// SYNC-11: both sides have a claim. Unresolved while `direction` is `None`.
    pub conflict: bool,
    /// The other row of a detected move.
    pub partner: Option<u32>,
}

impl PlanRow {
    pub fn path(&self) -> &str {
        self.diff.display_path()
    }
    pub fn category(&self) -> Category {
        self.diff.category
    }
    pub fn is_blocked(&self) -> bool {
        self.diff.blocked.is_some()
    }
    pub fn is_unresolved_conflict(&self) -> bool {
        self.conflict && self.direction == Direction::None && self.diff.blocked.is_none()
    }
    pub fn left_size(&self) -> Option<u64> {
        self.diff.left.as_ref().filter(|m| !m.is_dir).map(|m| m.size)
    }
    pub fn right_size(&self) -> Option<u64> {
        self.diff.right.as_ref().filter(|m| !m.is_dir).map(|m| m.size)
    }
}

macro_rules! totals {
    ($($(#[$doc:meta])* $name:ident),* $(,)?) => {
        /// Counts and bytes of a plan (SYNC-6). File counts exclude folders.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
        pub struct Totals { $($(#[$doc])* pub $name: u64,)* }
        impl Totals {
            fn add(&mut self, o: &Totals) { $(self.$name += o.$name;)* }
            fn sub(&mut self, o: &Totals) { $(self.$name -= o.$name;)* }
        }
    };
}

totals! {
    create_left, create_right, update_left, update_right,
    /// Files deleted (or moved to the versions folder).
    delete_left, delete_right,
    move_left, move_right, keep_both,
    create_folders_left, create_folders_right, delete_folders_left, delete_folders_right,
    bytes_to_left, bytes_to_right, bytes_deleted_left, bytes_deleted_right,
    /// Conflicts still waiting for a decision.
    unresolved_conflicts,
    /// Items that must not be touched (unreadable folder, name clash, ...).
    blocked,
    /// Differences that are deliberately left as they are.
    left_alone,
}

impl Totals {
    /// Rows that will change something.
    pub fn operations(&self) -> u64 {
        self.create_left
            + self.create_right
            + self.update_left
            + self.update_right
            + self.delete_left
            + self.delete_right
            + self.move_left
            + self.move_right
            + self.keep_both
            + self.create_folders_left
            + self.create_folders_right
            + self.delete_folders_left
            + self.delete_folders_right
    }
    pub fn deletions(&self, side: Side) -> u64 {
        match side {
            Side::Left => self.delete_left,
            Side::Right => self.delete_right,
        }
    }
    pub fn bytes_to_transfer(&self) -> u64 {
        self.bytes_to_left + self.bytes_to_right
    }
}

/// One engine action and the plan row it belongs to.
#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    pub phase: i32,
    pub action: Action,
    /// What the engine checks again right before the action (SYNC-6).
    pub expected: Expected,
    pub row: u32,
}

/// A reviewable plan for one folder pair (SYNC-6).
#[derive(Debug, Clone)]
pub struct Plan {
    pub job_name: String,
    pub pair: FolderPair,
    pub mode: Mode,
    pub left: SideInfo,
    pub right: SideInfo,
    pub equal_files: u64,
    pub scanned_at_ms: i64,
    /// Items remembered from earlier runs (0 on a first run).
    pub state_rows: u64,
    pub content_bytes_needed: u64,
    pub content_unverified: u64,
    rows: Vec<PlanRow>,
    totals: Totals,
    deleted: DeletionPolicy,
    links: HashMap<u32, (u32, u32)>,
    pub(crate) fold_case: bool,
    pub(crate) decode_names: bool,
    pub(crate) state_pair: Option<i64>,
    pub(crate) in_sync: Vec<StateRow>,
    pub(crate) stale_state: Vec<String>,
}

struct Decision {
    direction: Direction,
    reason: &'static str,
    conflict: bool,
}

fn go(direction: Direction, reason: &'static str) -> Decision {
    Decision { direction, reason, conflict: false }
}

const R_BOTH_CHANGED: &str = "Changed on both sides since the last synchronization. Choose which copy to keep.";
const R_NO_RECORD: &str =
    "The two copies differ and there is no record of which one changed. Choose which copy to keep.";
const R_SAME_TIME: &str = "Same date but different size. Choose which copy to keep.";
const R_UNVERIFIED: &str = "The contents were not compared because that needs a download. Compare again with downloading allowed, or choose a direction.";
const R_LEFT_CHANGED_RIGHT_DELETED: &str =
    "Changed on the left and deleted on the right since the last synchronization. Choose what to keep.";
const R_RIGHT_CHANGED_LEFT_DELETED: &str =
    "Changed on the right and deleted on the left since the last synchronization. Choose what to keep.";
const R_UNDECIDABLE: &str = "The two sides disagree in a way that cannot be decided automatically. Choose a direction.";

fn conflict(d: &Diff, job: &SyncJob, reason: &'static str, use_rule: bool) -> Decision {
    let ask = Decision { direction: Direction::None, reason, conflict: true };
    if !use_rule {
        return ask;
    }
    let restore = |to: Direction| Decision {
        direction: to,
        reason: "Changed on one side and deleted on the other. The changed file is kept (your conflict rule).",
        conflict: true,
    };
    match (job.conflicts, &d.left, &d.right) {
        (ConflictRule::Ask, _, _) => ask,
        (_, Some(_), None) => restore(Direction::Right),
        (_, None, Some(_)) => restore(Direction::Left),
        (ConflictRule::KeepNewer, Some(l), Some(r)) => match (l.mtime_ms, r.mtime_ms) {
            (Some(a), Some(b)) if !times_equal(Some(a), Some(b), job.tolerance_ms(), job.ignore_one_hour_shift) => {
                Decision {
                    direction: if a > b { Direction::Right } else { Direction::Left },
                    reason: "Both sides changed. The newer copy replaces the older one (your conflict rule).",
                    conflict: true,
                }
            }
            _ => ask,
        },
        (ConflictRule::KeepBoth, Some(l), Some(r)) if !l.is_dir && !r.is_dir => Decision {
            direction: Direction::Both,
            reason: "Both sides changed. Both copies are kept; the right one gets a \"conflict\" name (your conflict rule).",
            conflict: true,
        },
        _ => ask,
    }
}

fn decide(d: &Diff, job: &SyncJob) -> Decision {
    use Category::*;
    use Direction::{Left, None as Stay, Right};
    if let Some(b) = d.blocked {
        return Decision { direction: Stay, reason: b.message(), conflict: d.category == Conflict };
    }
    let folder = d.is_dir;
    match job.mode {
        Mode::Mirror => match d.category {
            LeftOnly if folder => go(Right, "Only on the left. The folder will be created on the right."),
            LeftOnly => go(Right, "Only on the left. It will be copied to the right."),
            RightOnly => go(Right, "Only on the right. It will be deleted there so the right matches the left."),
            LeftNewer => go(Right, "Newer on the left. The right copy will be replaced."),
            RightNewer => go(Right, "Changed on the right. It will be replaced so the right matches the left."),
            Different => go(Right, "The two copies differ. The right copy will be replaced."),
            Conflict | Equal => conflict(d, job, if d.unverified { R_UNVERIFIED } else { R_UNDECIDABLE }, false),
        },
        Mode::Update => match d.category {
            LeftOnly if folder => go(Right, "Only on the left. The folder will be created on the right."),
            LeftOnly => go(Right, "Only on the left. It will be copied to the right."),
            LeftNewer => go(Right, "Newer on the left. The right copy will be replaced."),
            RightOnly => go(Stay, "Only on the right. Left alone: Update never deletes."),
            RightNewer => go(Stay, "Newer on the right. Left alone."),
            Different if job.compare == CompareBy::TimeAndSize => conflict(d, job, R_SAME_TIME, false),
            Different => go(Right, "The two copies differ. The right copy will be replaced."),
            Conflict | Equal => conflict(d, job, if d.unverified { R_UNVERIFIED } else { R_UNDECIDABLE }, false),
        },
        Mode::Custom(c) => {
            let dir = match d.category {
                LeftOnly => c.left_only,
                RightOnly => c.right_only,
                LeftNewer => c.left_newer,
                RightNewer => c.right_newer,
                Different => c.different,
                Conflict | Equal => {
                    return conflict(d, job, if d.unverified { R_UNVERIFIED } else { R_UNDECIDABLE }, true);
                }
            };
            // "Keep both" is a conflict resolution, not a category action.
            let dir = if dir == Direction::Both { Stay } else { dir };
            go(
                dir,
                if dir == Stay {
                    "Left alone (your custom rules)."
                } else {
                    "Your custom rule for this kind of difference."
                },
            )
        }
        Mode::TwoWay => match (d.category, d.baseline) {
            (Conflict | Equal, _) => conflict(d, job, if d.unverified { R_UNVERIFIED } else { R_UNDECIDABLE }, true),
            // SYNC-4: without a record, nothing is a deletion.
            (LeftOnly, Baseline::None) if folder => {
                go(Right, "New folder on the left. It will be created on the right.")
            }
            (LeftOnly, Baseline::None) => go(Right, "New on the left. It will be copied to the right."),
            (RightOnly, Baseline::None) if folder => {
                go(Left, "New folder on the right. It will be created on the left.")
            }
            (RightOnly, Baseline::None) => go(Left, "New on the right. It will be copied to the left."),
            (LeftNewer, Baseline::None) => go(Right, "Newer on the left. The right copy will be replaced."),
            (RightNewer, Baseline::None) => go(Left, "Newer on the right. The left copy will be replaced."),
            (Different, Baseline::None) => {
                conflict(d, job, if job.compare == CompareBy::TimeAndSize { R_SAME_TIME } else { R_NO_RECORD }, true)
            }
            (LeftOnly, Baseline::Known { left_changed: false, .. }) => {
                go(Left, "Deleted on the right since the last synchronization. It will be deleted on the left too.")
            }
            (LeftOnly, Baseline::Known { .. }) => conflict(d, job, R_LEFT_CHANGED_RIGHT_DELETED, true),
            (RightOnly, Baseline::Known { right_changed: false, .. }) => {
                go(Right, "Deleted on the left since the last synchronization. It will be deleted on the right too.")
            }
            (RightOnly, Baseline::Known { .. }) => conflict(d, job, R_RIGHT_CHANGED_LEFT_DELETED, true),
            (_, Baseline::Known { left_changed: true, right_changed: false }) => {
                go(Right, "Changed on the left since the last synchronization. The right copy will be replaced.")
            }
            (_, Baseline::Known { left_changed: false, right_changed: true }) => {
                go(Left, "Changed on the right since the last synchronization. The left copy will be replaced.")
            }
            (_, Baseline::Known { left_changed: true, right_changed: true }) => conflict(d, job, R_BOTH_CHANGED, true),
            (LeftNewer, _) => go(Right, "Newer on the left. The right copy will be replaced."),
            (RightNewer, _) => go(Left, "Newer on the right. The left copy will be replaced."),
            (Different, _) => conflict(d, job, R_SAME_TIME, true),
        },
    }
}

fn op_for(d: &Diff, direction: Direction) -> Operation {
    match (direction, d.left.is_some(), d.right.is_some()) {
        (Direction::Right, true, false) => Operation::CreateRight,
        (Direction::Right, false, true) => Operation::DeleteRight,
        (Direction::Right, true, true) => Operation::UpdateRight,
        (Direction::Left, false, true) => Operation::CreateLeft,
        (Direction::Left, true, false) => Operation::DeleteLeft,
        (Direction::Left, true, true) => Operation::UpdateLeft,
        (Direction::Both, true, true) if !d.is_dir => Operation::KeepBoth,
        _ => Operation::Nothing,
    }
}

fn contribution(r: &PlanRow) -> Totals {
    let mut t = Totals::default();
    let d = &r.diff;
    let lsize = d.left.as_ref().map_or(0, |m| m.size);
    let rsize = d.right.as_ref().map_or(0, |m| m.size);
    match r.op {
        Operation::Nothing => {
            if d.blocked.is_some() {
                t.blocked = 1;
            } else if r.conflict {
                t.unresolved_conflicts = 1;
            } else {
                t.left_alone = 1;
            }
        }
        Operation::CreateRight if d.is_dir => t.create_folders_right = 1,
        Operation::CreateLeft if d.is_dir => t.create_folders_left = 1,
        Operation::DeleteRight if d.is_dir => t.delete_folders_right = 1,
        Operation::DeleteLeft if d.is_dir => t.delete_folders_left = 1,
        Operation::CreateRight => (t.create_right, t.bytes_to_right) = (1, lsize),
        Operation::CreateLeft => (t.create_left, t.bytes_to_left) = (1, rsize),
        Operation::UpdateRight => (t.update_right, t.bytes_to_right) = (1, lsize),
        Operation::UpdateLeft => (t.update_left, t.bytes_to_left) = (1, rsize),
        Operation::DeleteRight => (t.delete_right, t.bytes_deleted_right) = (1, rsize),
        Operation::DeleteLeft => (t.delete_left, t.bytes_deleted_left) = (1, lsize),
        Operation::MoveRight => t.move_right = 1,
        Operation::MoveLeft => t.move_left = 1,
        Operation::MovedAway => {}
        Operation::KeepBoth => (t.keep_both, t.bytes_to_right, t.bytes_to_left) = (1, lsize, rsize),
    }
    t
}

/// `dir/name.ext` becomes `dir/name<suffix>.ext`.
pub(crate) fn with_suffix(rel: &str, suffix: &str) -> String {
    let (dir, name) = match rel.rfind('/') {
        Some(i) => (&rel[..=i], &rel[i + 1..]),
        None => ("", rel),
    };
    match name.rfind('.').filter(|&i| i > 0) {
        Some(i) => format!("{dir}{}{suffix}{}", &name[..i], &name[i..]),
        None => format!("{dir}{name}{suffix}"),
    }
}

fn ancestors(key: &str) -> impl Iterator<Item = &str> {
    let mut cur = key;
    std::iter::from_fn(move || {
        let i = cur.rfind('/')?;
        cur = &cur[..i];
        Some(cur)
    })
}

/// Build the plan for a comparison (SYNC-6). Nothing is changed anywhere.
pub fn plan(cmp: &Comparison, job: &SyncJob) -> Plan {
    let mut rows: Vec<PlanRow> = Vec::with_capacity(cmp.diffs.len());
    for d in &cmp.diffs {
        let dec = decide(d, job);
        let op = op_for(d, dec.direction);
        let direction = if op == Operation::Nothing { Direction::None } else { dec.direction };
        rows.push(PlanRow {
            diff: d.clone(),
            direction,
            op,
            reason: dec.reason,
            conflict: dec.conflict,
            partner: None,
        });
    }
    let mut links = HashMap::new();
    for &(l, r) in &cmp.same_content {
        links.insert(l, (l, r));
        links.insert(r, (l, r));
    }
    let mut p = Plan {
        job_name: job.name.clone(),
        pair: cmp.pair.clone(),
        mode: job.mode,
        left: cmp.left.clone(),
        right: cmp.right.clone(),
        equal_files: cmp.equal_files,
        scanned_at_ms: cmp.scanned_at_ms,
        state_rows: cmp.state_rows,
        content_bytes_needed: cmp.content_bytes_needed,
        content_unverified: cmp.content_unverified,
        rows,
        totals: Totals::default(),
        deleted: job.deleted.clone(),
        links,
        fold_case: cmp.fold_case,
        decode_names: cmp.decode_names,
        state_pair: cmp.state_pair,
        in_sync: cmp.in_sync.clone(),
        stale_state: cmp.stale_state.clone(),
    };
    for r in &p.rows {
        let c = contribution(r);
        p.totals.add(&c);
    }
    for &(l, r) in &cmp.same_content {
        p.try_link(l, r);
    }
    p
}

impl Plan {
    pub fn rows(&self) -> &[PlanRow] {
        &self.rows
    }
    pub fn totals(&self) -> &Totals {
        &self.totals
    }
    pub fn is_empty(&self) -> bool {
        self.totals.operations() == 0
    }
    pub fn deletion_policy(&self) -> &DeletionPolicy {
        &self.deleted
    }

    fn side(&self, side: Side) -> &SideInfo {
        match side {
            Side::Left => &self.left,
            Side::Right => &self.right,
        }
    }

    fn retotal(&mut self, idx: u32, change: impl FnOnce(&mut PlanRow)) {
        let row = &mut self.rows[idx as usize];
        let before = contribution(row);
        change(row);
        let after = contribution(row);
        self.totals.sub(&before);
        self.totals.add(&after);
    }

    /// SYNC-5: turn "copy the new name, delete the old name" into one rename.
    fn try_link(&mut self, l: u32, r: u32) {
        let (lop, rop) = (self.rows[l as usize].op, self.rows[r as usize].op);
        let (new, old, op) = match (lop, rop) {
            // The left side renamed the file: do the same on the right.
            (Operation::CreateRight, Operation::DeleteRight) => (l, r, Operation::MoveRight),
            // The right side renamed the file: do the same on the left.
            (Operation::DeleteLeft, Operation::CreateLeft) => (r, l, Operation::MoveLeft),
            _ => return,
        };
        self.retotal(new, |row| {
            row.op = op;
            row.partner = Some(old);
            row.reason =
                "Renamed or moved on the other side. The same rename is made here instead of copying the file again.";
        });
        self.retotal(old, |row| {
            row.op = Operation::MovedAway;
            row.partner = Some(new);
            row.reason = "This is the old name of a file that was renamed or moved.";
        });
    }

    fn unlink(&mut self, a: u32) {
        let Some(b) = self.rows[a as usize].partner else { return };
        for i in [a, b] {
            self.retotal(i, |row| {
                row.partner = None;
                row.op = op_for(&row.diff, row.direction);
            });
        }
    }

    /// SYNC-6: change what happens to one row. Totals follow.
    ///
    /// `Right` makes the right side match the left for this item (copy, replace
    /// or delete on the right), `Left` the reverse, `None` leaves the item
    /// alone and `Both` keeps both versions of a file that exists on both sides.
    pub fn set_direction(&mut self, row: usize, direction: Direction) -> Result<()> {
        let Some(r) = self.rows.get(row) else {
            return Err(SyncError::Config(format!("The plan has no row {row}.")));
        };
        if let Some(b) = r.diff.blocked {
            return Err(SyncError::Config(format!("{}: {}", r.path(), b.message())));
        }
        if direction != Direction::None && op_for(&r.diff, direction) == Operation::Nothing {
            return Err(SyncError::Config(format!(
                "{}: both copies can only be kept for a file that exists on both sides.",
                r.path()
            )));
        }
        let idx = row as u32;
        self.unlink(idx);
        self.retotal(idx, |r| {
            r.direction = direction;
            r.op = op_for(&r.diff, direction);
            r.reason = "Chosen by you.";
        });
        if let Some(&(l, r)) = self.links.get(&idx) {
            self.try_link(l, r);
        }
        Ok(())
    }

    /// Set the same direction on every row that allows it (the "swap all" buttons).
    pub fn set_all(&mut self, direction: Direction) {
        for i in 0..self.rows.len() {
            let _ = self.set_direction(i, direction);
        }
    }

    fn location(&self, side: Side, rel: &str) -> Option<Location> {
        let root = &self.side(side).location;
        let rel = VPath::parse(rel).ok()?;
        (!rel.is_root()).then(|| Location::new(root.remote.clone(), root.path.join_path(&rel)))
    }

    /// Where the previous version of `rel` goes under the Versioning policy.
    fn version_location(&self, rel: &str) -> Option<Location> {
        let DeletionPolicy::Versioning { folder, .. } = &self.deleted else { return None };
        let dated = with_suffix(rel, &format!(" ({})", stamp(self.scanned_at_ms)));
        Some(Location::new(folder.remote.clone(), folder.path.join_path(&VPath::parse(&dated).ok()?)))
    }

    /// The names a "keep both" row gives the right-hand copy: `(on the left, on the right)`.
    pub fn keep_both_names(&self, row: &PlanRow) -> (String, String) {
        let suffix = format!(" (conflict, right copy {})", stamp(self.scanned_at_ms));
        (with_suffix(row.diff.rel(Side::Left), &suffix), with_suffix(row.diff.rel(Side::Right), &suffix))
    }

    /// Engine actions with the row each belongs to, in execution order (SYNC-7):
    /// moves, deletions (children before parents), new folders (parents
    /// first), then copies and updates.
    pub fn steps(&self) -> Vec<Step> {
        self.steps_skipping(&HashSet::new())
    }

    pub(crate) fn steps_skipping(&self, skip: &HashSet<u32>) -> Vec<Step> {
        let acts = |r: &PlanRow, i: u32| r.op != Operation::Nothing && !skip.contains(&i);
        // Folders that still hold something after the run are not deleted.
        let mut keep: [HashSet<&str>; 2] = [HashSet::new(), HashSet::new()];
        // Folders that get a file anyway need no marker on a store without real folders.
        let mut filled: [HashSet<&str>; 2] = [HashSet::new(), HashSet::new()];
        for (i, r) in self.rows.iter().enumerate() {
            let active = acts(r, i as u32);
            for (s, side) in [Side::Left, Side::Right].into_iter().enumerate() {
                let present = r.diff.side(side).is_some();
                let (removed, added) = match (r.op, side) {
                    _ if !active => (false, false),
                    (Operation::DeleteLeft, Side::Left) | (Operation::DeleteRight, Side::Right) => (true, false),
                    (Operation::MovedAway, _) => {
                        let moved_here = r.partner.and_then(|p| self.rows.get(p as usize)).is_some_and(|p| {
                            matches!(
                                (p.op, side),
                                (Operation::MoveLeft, Side::Left) | (Operation::MoveRight, Side::Right)
                            )
                        });
                        (moved_here, false)
                    }
                    (Operation::CreateLeft | Operation::MoveLeft, Side::Left) => (false, !r.diff.is_dir),
                    (Operation::CreateRight | Operation::MoveRight, Side::Right) => (false, !r.diff.is_dir),
                    _ => (false, false),
                };
                if present && !removed {
                    for a in ancestors(&r.diff.key) {
                        if !keep[s].insert(a) {
                            break;
                        }
                    }
                }
                if added && !self.side(side).real_directories {
                    for a in ancestors(&r.diff.key) {
                        if !filled[s].insert(a) {
                            break;
                        }
                    }
                }
            }
        }

        let (mut moves, mut del_files, mut del_dirs, mut mkdirs, mut copies) = (vec![], vec![], vec![], vec![], vec![]);
        for (i, r) in self.rows.iter().enumerate() {
            let row = i as u32;
            if !acts(r, row) {
                continue;
            }
            let d = &r.diff;
            let size = |side: Side| d.side(side).map_or(0, |m| m.size);
            let step = |phase: i32, action: Action| Step { phase, action, expected: Expected::default(), row };
            let seen = |side: Side| d.side(side).map(|m| Seen { size: m.size, mtime_ms: m.mtime_ms });
            let check = |s: Step, source: Option<Seen>, target: Option<Target>| Step {
                expected: Expected { source, target },
                ..s
            };
            // `to` is the side that is brought in line with the other.
            let (to, from) = match r.op {
                Operation::CreateLeft | Operation::UpdateLeft | Operation::DeleteLeft | Operation::MoveLeft => {
                    (Side::Left, Side::Right)
                }
                _ => (Side::Right, Side::Left),
            };
            let s = to as usize;
            let (Some(here), Some(there)) = (self.location(to, d.rel(to)), self.location(from, d.rel(from))) else {
                continue;
            };
            match r.op {
                Operation::Nothing | Operation::MovedAway => {}
                Operation::CreateLeft | Operation::CreateRight if d.is_dir => {
                    if self.side(to).real_directories || !filled[s].contains(&*d.key) {
                        mkdirs.push((d.key.matches('/').count(), step(PHASE_CREATE_FOLDERS, Action::Mkdir(here))));
                    }
                }
                Operation::CreateLeft | Operation::CreateRight => {
                    copies.push(check(
                        step(PHASE_COPIES, Action::Copy { from: there, to: here, size: size(from) }),
                        seen(from),
                        Some(Target::Absent),
                    ));
                }
                Operation::UpdateLeft | Operation::UpdateRight => {
                    // SYNC-7: the old version is set aside first and stays in
                    // the versions folder whatever happens to the copy.
                    // Once it is, the copy is made whatever the source looks like by then.
                    let (source, target) = match self.version_location(d.rel(to)) {
                        Some(v) => {
                            let aside = step(PHASE_MOVES, Action::Move { from: here.clone(), to: v, size: size(to) });
                            moves.push(check(aside, seen(to), None));
                            (None, Some(Target::Absent))
                        }
                        None => (seen(from), seen(to).map(Target::File)),
                    };
                    let copy = step(PHASE_COPIES, Action::Copy { from: there, to: here, size: size(from) });
                    copies.push(check(copy, source, target));
                }
                Operation::DeleteLeft | Operation::DeleteRight if d.is_dir => {
                    let held = if to == Side::Left { d.keep_left } else { d.keep_right };
                    if !held && !keep[s].contains(&*d.key) {
                        let depth = d.key.matches('/').count();
                        del_dirs.push((depth, step(PHASE_DELETE_FOLDERS, Action::Delete { at: here, is_dir: true })));
                    }
                }
                Operation::DeleteLeft | Operation::DeleteRight => match self.version_location(d.rel(to)) {
                    Some(v) => {
                        let aside = step(PHASE_MOVES, Action::Move { from: here, to: v, size: size(to) });
                        moves.push(check(aside, seen(to), None));
                    }
                    None => {
                        let delete = step(PHASE_DELETE_FILES, Action::Delete { at: here, is_dir: false });
                        del_files.push(check(delete, seen(to), None));
                    }
                },
                Operation::MoveLeft | Operation::MoveRight => {
                    let old = r.partner.and_then(|p| self.rows.get(p as usize));
                    if let Some((o, from)) = old.and_then(|o| Some((o, self.location(to, o.diff.rel(to))?))) {
                        let before = o.diff.side(to).map(|m| Seen { size: m.size, mtime_ms: m.mtime_ms });
                        moves.push(check(
                            step(PHASE_MOVES, Action::Move { from, to: here, size: size(from_side(r.op)) }),
                            before,
                            Some(Target::Absent),
                        ));
                    }
                }
                Operation::KeepBoth => {
                    let (left_new, right_new) = self.keep_both_names(r);
                    let (Some(left_new), Some(right_new)) =
                        (self.location(Side::Left, &left_new), self.location(Side::Right, &right_new))
                    else {
                        continue;
                    };
                    // `here` is the right copy, `there` the left one.
                    let aside = Action::Move { from: here.clone(), to: right_new.clone(), size: size(Side::Right) };
                    moves.push(check(step(PHASE_MOVES, aside), seen(Side::Right), Some(Target::Absent)));
                    let left = Action::Copy { from: there, to: here, size: size(Side::Left) };
                    copies.push(check(step(PHASE_COPIES, left), None, Some(Target::Absent)));
                    let back = Action::Copy { from: right_new, to: left_new, size: size(Side::Right) };
                    copies.push(check(step(PHASE_COPIES, back), None, Some(Target::Absent)));
                }
            }
        }
        // Children before parents, then parents before children.
        del_dirs.sort_by_key(|a| std::cmp::Reverse(a.0));
        mkdirs.sort_by_key(|a| a.0);
        let mut out = moves;
        out.extend(del_files);
        out.extend(del_dirs.into_iter().map(|(_, s)| s));
        out.extend(mkdirs.into_iter().map(|(_, s)| s));
        out.extend(copies);
        out
    }

    /// The batch for the engine: `(phase, action)` in execution order (SYNC-7).
    pub fn to_actions(&self) -> Vec<(i32, Action)> {
        self.steps().into_iter().map(|s| (s.phase, s.action)).collect()
    }

    /// SYNC-8: should this plan stop and ask before anything is changed?
    pub fn guard(&self, limits: &GuardLimits) -> Option<GuardStop> {
        let t = &self.totals;
        let deletions = t.delete_left + t.delete_right;
        if limits.stop_on_empty_root {
            for side in [Side::Left, Side::Right] {
                let info = self.side(side);
                if !(info.root_missing || info.root_empty) || (deletions == 0 && self.state_rows == 0) {
                    continue;
                }
                let place = info.location.to_string();
                return Some(if info.root_missing {
                    GuardStop::RootMissing { side, place, deletions }
                } else {
                    GuardStop::RootEmpty { side, place, deletions }
                });
            }
        }
        if limits.max_delete_count > 0 && deletions > limits.max_delete_count {
            return Some(GuardStop::TooManyDeletions { deletions, limit: limits.max_delete_count });
        }
        if limits.max_delete_percent > 0 {
            for side in [Side::Left, Side::Right] {
                let (n, files) = (t.deletions(side), self.side(side).files);
                if n > 0 && n * 100 > files * u64::from(limits.max_delete_percent) {
                    return Some(GuardStop::TooLargeShare {
                        side,
                        deletions: n,
                        files,
                        limit_percent: limits.max_delete_percent,
                    });
                }
            }
        }
        None
    }

    /// Things the user should know before running, in plain language.
    pub fn warnings(&self) -> Vec<String> {
        let t = &self.totals;
        let mut out = Vec::new();
        for (side, info) in [(Side::Left, &self.left), (Side::Right, &self.right)] {
            for u in &info.unreadable {
                out.push(format!(
                    "The folder \"{}\" on the {side} side could not be read ({}). Nothing inside it will be changed or deleted on either side.",
                    u.path, u.error
                ));
            }
            let deletes =
                t.deletions(side) + if side == Side::Left { t.delete_folders_left } else { t.delete_folders_right };
            if deletes > 0 && self.deleted == DeletionPolicy::RecycleBin && !info.trash {
                out.push(format!(
                    "{} has no recycle bin. Files deleted on the {side} side are removed permanently.",
                    info.display_name
                ));
            }
            let (writes, replaced) = match side {
                Side::Left => {
                    (t.create_left + t.update_left + t.delete_left + t.move_left + t.keep_both, t.update_left)
                }
                Side::Right => {
                    (t.create_right + t.update_right + t.delete_right + t.move_right + t.keep_both, t.update_right)
                }
            };
            if writes > 0 && !info.writable {
                out.push(format!(
                    "{} is read-only, so changes planned for the {side} side will fail.",
                    info.display_name
                ));
            }
            if replaced > 0 && self.deleted == DeletionPolicy::RecycleBin {
                out.push(format!(
                    "{replaced} file(s) on the {side} side will be replaced. The replaced versions are not kept; choose a versions folder to keep them."
                ));
            }
            if info.symlinks_skipped > 0 {
                out.push(format!(
                    "{} link(s) on the {side} side were skipped. Links are not synchronized.",
                    info.symlinks_skipped
                ));
            }
        }
        if t.unresolved_conflicts > 0 {
            out.push(format!(
                "{} conflict(s) need a decision. They are left alone until you choose a direction.",
                t.unresolved_conflicts
            ));
        }
        if self.content_unverified > 0 {
            out.push(format!(
                "{} file(s) could not be compared by content without downloading {} bytes.",
                self.content_unverified, self.content_bytes_needed
            ));
        }
        let renamed = self.rows.iter().filter(|r| r.diff.renamed_for_target && r.op != Operation::Nothing).count();
        if renamed > 0 {
            out.push(format!(
                "{renamed} name(s) contain characters the other side does not allow. Look-alike characters are used there, and changed back when the file returns."
            ));
        }
        out
    }

    /// The short description shown for a dry run.
    pub fn summary(&self, limits: &GuardLimits) -> PlanSummary {
        PlanSummary {
            job_name: self.job_name.clone(),
            pair: self.pair.clone(),
            totals: self.totals,
            equal_files: self.equal_files,
            differences: self.rows.len() as u64,
            guard: self.guard(limits),
            warnings: self.warnings(),
        }
    }
}

fn from_side(op: Operation) -> Side {
    if op == Operation::MoveLeft { Side::Right } else { Side::Left }
}

/// What a dry run reports (SYNC-6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlanSummary {
    pub job_name: String,
    pub pair: FolderPair,
    pub totals: Totals,
    pub equal_files: u64,
    pub differences: u64,
    /// Set when a real run would stop and ask (SYNC-8).
    pub guard: Option<GuardStop>,
    pub warnings: Vec<String>,
}
