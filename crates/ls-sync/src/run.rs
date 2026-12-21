//! Running a plan through the engine, and the whole-job helpers.

use crate::compare::{CompareOptions, Comparison, Meta, ProgressFn, compare, make_key, now_ms, patiently};
use crate::error::{Result, SyncError};
use crate::lock::{LockOptions, LockTarget, SyncLock};
use crate::model::{DeletionPolicy, FolderPair, Retention, Side, SyncJob};
use crate::plan::{Operation, Plan, PlanRow, PlanSummary, Step, Totals, plan};
use crate::state::{SideState, StateDb, StateRow};
use crate::time::{DAY_MS, parse_stamp};
use futures::StreamExt;
use ls_engine::{Action, CHANGED_SINCE_PREVIEW, ConflictPolicy, Engine, ItemState, JobId, JobSpec, JobState, Location};
use ls_vfs::{DynBackend, Entry, ErrorKind, VPath};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
pub struct RunOptions {
    pub lock: LockOptions,
    /// SYNC-6: look at every planned item again just before the run and leave
    /// out the ones that changed since the preview.
    pub recheck: bool,
    /// Run even though a safety guard would stop (the user confirmed, or `--yes`).
    pub override_guard: bool,
    /// Apply the retention rules of the versions folder after the run.
    pub prune_versions: bool,
    /// Bytes per second for the batch; 0 = unlimited.
    pub limit_bps: u64,
    pub max_connections: Option<usize>,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            lock: LockOptions::default(),
            recheck: true,
            override_guard: false,
            prune_versions: true,
            limit_bps: 0,
            max_connections: None,
        }
    }
}

/// An item that did not go through.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Problem {
    pub path: String,
    pub message: String,
}

/// What a run did for one folder pair.
#[derive(Debug, Clone, Serialize)]
pub struct SyncReport {
    pub job_name: String,
    pub pair: FolderPair,
    /// The engine job that carried out the batch, if there was anything to do.
    pub engine_job: Option<JobId>,
    pub job_state: Option<JobState>,
    /// What the plan set out to do.
    pub planned: Totals,
    /// Plan rows that were carried out completely.
    pub completed: u64,
    pub failed: Vec<Problem>,
    /// Items the engine skipped, and items that changed since the preview.
    pub skipped: Vec<Problem>,
    pub unresolved_conflicts: u64,
    pub blocked: u64,
    /// Folders that could not be read, so that nothing in them was compared.
    pub unreadable: u64,
    /// Old versions removed by the retention rules.
    pub versions_pruned: u64,
    pub warnings: Vec<String>,
}

impl SyncReport {
    /// Everything was compared, and everything that was planned was done.
    pub fn is_complete(&self) -> bool {
        self.failed.is_empty()
            && self.skipped.is_empty()
            && self.unreadable == 0
            && self.job_state.is_none_or(|s| s == JobState::Done)
    }
}

fn side_state(e: &Entry) -> SideState {
    SideState {
        size: e.size,
        mtime_ms: e.mtime_ms,
        file_id: e.file_id.clone(),
        checksum: e.checksum.as_ref().map(|c| format!("{:?}:{}", c.kind, c.hex)),
    }
}

fn creates_on(op: Operation, side: Side) -> bool {
    matches!(
        (op, side),
        (Operation::CreateLeft | Operation::MoveLeft, Side::Left)
            | (Operation::CreateRight | Operation::MoveRight, Side::Right)
    )
}

struct Sides<'a> {
    plan: &'a Plan,
    left: &'a DynBackend,
    right: &'a DynBackend,
}

impl Sides<'_> {
    fn backend(&self, side: Side) -> &DynBackend {
        match side {
            Side::Left => self.left,
            Side::Right => self.right,
        }
    }
    fn path(&self, side: Side, rel: &str) -> Option<VPath> {
        let root = match side {
            Side::Left => &self.plan.pair.left.path,
            Side::Right => &self.plan.pair.right.path,
        };
        root.join(rel).ok()
    }
    async fn stat(&self, side: Side, rel: &str) -> ls_vfs::Result<Option<Entry>> {
        let Some(p) = self.path(side, rel) else { return Ok(None) };
        patiently(|| ls_vfs::stat_opt(self.backend(side).as_ref(), &p)).await
    }

    /// Is `rel` on `side` still what the scan saw (`None`: still absent)?
    async fn still(&self, side: Side, rel: &str, expected: Option<&Meta>) -> bool {
        match (self.stat(side, rel).await, expected) {
            (Ok(None), None) => true,
            (Ok(Some(e)), Some(m)) if m.is_dir => e.is_dir(),
            (Ok(Some(e)), Some(m)) => e.is_file() && e.size == m.size && e.mtime_ms == m.mtime_ms,
            _ => false,
        }
    }

    /// "Keep both" rows whose new name for the right-hand copy is already in
    /// use on either side. The name carries the time of the comparison to the
    /// second, so two conflicts on one file within a second would otherwise
    /// write the second copy over the first.
    async fn taken_names(&self) -> Vec<u32> {
        let mut taken = Vec::new();
        for (i, r) in self.plan.rows().iter().enumerate().filter(|(_, r)| r.op == Operation::KeepBoth) {
            let (left_new, right_new) = self.plan.keep_both_names(r);
            for (side, rel) in [(Side::Left, &left_new), (Side::Right, &right_new)] {
                // Anything but a clear "not there" counts as taken.
                if !matches!(self.stat(side, rel).await, Ok(None)) {
                    taken.push(i as u32);
                    break;
                }
            }
        }
        taken
    }

    /// SYNC-6: rows whose files changed since the preview.
    async fn changed_rows(&self) -> HashSet<u32> {
        let rows = self.plan.rows();
        let checks = rows.iter().enumerate().filter(|(_, r)| r.op != Operation::Nothing).flat_map(|(i, r)| {
            [Side::Left, Side::Right].into_iter().filter_map(move |side| match r.diff.side(side) {
                Some(m) => Some((i as u32, side, &*m.rel, Some(m))),
                None if creates_on(r.op, side) => Some((i as u32, side, r.diff.rel(side), None)),
                None => None,
            })
        });
        let mut results = futures::stream::iter(checks)
            .map(|(i, side, rel, expected)| async move { (i, self.still(side, rel, expected).await) })
            .buffer_unordered(16);
        let mut changed = HashSet::new();
        while let Some((i, ok)) = results.next().await {
            if !ok {
                changed.insert(i);
                // Both halves of a move stand or fall together.
                changed.extend(rows[i as usize].partner);
            }
        }
        changed
    }
}

enum Want {
    /// Record the row as in step; the side written to is read back first.
    Synced {
        key: String,
        is_dir: bool,
        written: Side,
        rel: String,
        other: SideState,
    },
    /// Both sides were written (the renamed copy of "keep both").
    SyncedBoth {
        key: String,
        left_rel: String,
        right_rel: String,
    },
    Forget(String),
}

fn wants(plan: &Plan, r: &PlanRow) -> Vec<Want> {
    let d = &r.diff;
    let key = d.key.to_string();
    let synced = |written: Side| {
        let other = d.side(written.other()).map(Meta::state).unwrap_or_default();
        Want::Synced { key: key.clone(), is_dir: d.is_dir, written, rel: d.rel(written).to_string(), other }
    };
    match r.op {
        Operation::Nothing | Operation::MovedAway => vec![],
        Operation::CreateLeft | Operation::UpdateLeft => vec![synced(Side::Left)],
        Operation::CreateRight | Operation::UpdateRight => vec![synced(Side::Right)],
        Operation::DeleteLeft | Operation::DeleteRight => vec![Want::Forget(key)],
        Operation::MoveLeft | Operation::MoveRight => {
            let written = if r.op == Operation::MoveLeft { Side::Left } else { Side::Right };
            let mut v = vec![synced(written)];
            if let Some(old) = r.partner.and_then(|p| plan.rows().get(p as usize)) {
                v.push(Want::Forget(old.diff.key.to_string()));
            }
            v
        }
        Operation::KeepBoth => {
            let (left_new, right_new) = plan.keep_both_names(r);
            vec![
                synced(Side::Right),
                Want::SyncedBoth {
                    key: make_key(&left_new, plan.fold_case, plan.decode_names),
                    left_rel: left_new,
                    right_rel: right_new,
                },
            ]
        }
    }
}

async fn record_state(db: &StateDb, pair_id: i64, sides: &Sides<'_>, done_rows: &[u32]) -> Result<()> {
    let plan = sides.plan;
    let mut forget: Vec<String> = plan.stale_state.clone();
    let all = done_rows.iter().flat_map(|&i| wants(plan, &plan.rows()[i as usize]));
    let mut synced = Vec::new();
    for w in all {
        match w {
            Want::Forget(k) => forget.push(k),
            other => synced.push(other),
        }
    }
    // Read back what was written, so the record holds what is really there
    // (a side that cannot keep modification times gets "now").
    let mut rows: Vec<StateRow> = futures::stream::iter(synced)
        .map(|w| async move {
            match w {
                Want::Synced { key, is_dir: true, .. } => {
                    Some(StateRow { path: key, is_dir: true, left: SideState::default(), right: SideState::default() })
                }
                Want::Synced { key, written, rel, other, .. } => {
                    let e = sides.stat(written, &rel).await.ok().flatten().filter(|e| e.is_file())?;
                    let (left, right) = match written {
                        Side::Left => (side_state(&e), other),
                        Side::Right => (other, side_state(&e)),
                    };
                    Some(StateRow { path: key, is_dir: false, left, right })
                }
                Want::SyncedBoth { key, left_rel, right_rel } => {
                    let l = sides.stat(Side::Left, &left_rel).await.ok().flatten()?;
                    let r = sides.stat(Side::Right, &right_rel).await.ok().flatten()?;
                    Some(StateRow { path: key, is_dir: false, left: side_state(&l), right: side_state(&r) })
                }
                Want::Forget(_) => None,
            }
        })
        .buffer_unordered(16)
        .filter_map(|r| async move { r })
        .collect()
        .await;
    rows.extend(plan.in_sync.iter().cloned());
    db.apply(pair_id, rows.iter(), forget.iter().map(String::as_str))
}

fn step_path(plan: &Plan, s: &Step) -> String {
    plan.rows().get(s.row as usize).map(|r| r.path().to_string()).unwrap_or_default()
}

/// Why a "keep both" row was left alone.
pub const NAME_TAKEN: &str = "A conflict copy with the same name already exists, so both copies were left as they are. Run the synchronization again.";

/// Carry out a plan (SYNC-6..10, SYNC-14).
///
/// The guard is checked first (unless overridden), both roots are locked, the
/// batch runs in the engine, and the state database is updated for exactly the
/// rows that completed. `state` may be `None` to run without remembering
/// anything (then a later two-way run cannot recognise deletions).
pub async fn run(
    engine: &Engine,
    job: &SyncJob,
    plan: &Plan,
    state: Option<&StateDb>,
    opts: &RunOptions,
) -> Result<SyncReport> {
    if !opts.override_guard
        && let Some(stop) = plan.guard(&job.guard)
    {
        return Err(SyncError::Guard(stop));
    }
    let left = engine.backend(&plan.pair.left.remote).await?;
    let right = engine.backend(&plan.pair.right.remote).await?;
    let targets = [
        LockTarget { backend: &left, location: &plan.pair.left, root_exists: !plan.left.root_missing },
        LockTarget { backend: &right, location: &plan.pair.right, root_exists: !plan.right.root_missing },
    ];
    let mut lock = SyncLock::acquire(&targets, &opts.lock).await?;
    let sides = Sides { plan, left: &left, right: &right };
    let result = run_locked(engine, job, &sides, state, opts, &mut lock).await;
    lock.release().await;
    result
}

async fn run_locked(
    engine: &Engine,
    job: &SyncJob,
    sides: &Sides<'_>,
    state: Option<&StateDb>,
    opts: &RunOptions,
    lock: &mut SyncLock,
) -> Result<SyncReport> {
    let plan = sides.plan;
    let totals = *plan.totals();
    let mut report = SyncReport {
        job_name: job.name.clone(),
        pair: plan.pair.clone(),
        engine_job: None,
        job_state: None,
        planned: totals,
        completed: 0,
        failed: vec![],
        skipped: vec![],
        unresolved_conflicts: totals.unresolved_conflicts,
        blocked: totals.blocked,
        unreadable: (plan.left.unreadable.len() + plan.right.unreadable.len()) as u64,
        versions_pruned: 0,
        warnings: plan.warnings(),
    };

    let mut changed = if opts.recheck { sides.changed_rows().await } else { HashSet::new() };
    let mut reported: Vec<u32> = changed.iter().copied().collect();
    reported.sort_unstable();
    for i in reported {
        report
            .skipped
            .push(Problem { path: plan.rows()[i as usize].path().to_string(), message: CHANGED_SINCE_PREVIEW.into() });
    }
    for i in sides.taken_names().await {
        if changed.insert(i) {
            report
                .skipped
                .push(Problem { path: plan.rows()[i as usize].path().to_string(), message: NAME_TAKEN.into() });
        }
    }

    let steps = plan.steps_skipping(&changed);
    let mut done_rows: Vec<u32> = Vec::new();
    if !steps.is_empty() {
        let actions: Vec<(i32, Action)> = steps.iter().map(|s| (s.phase, s.action.clone())).collect();
        let mut spec = JobSpec::batch(format!("Synchronize: {}", job.name), actions).with(|o| {
            // The plan already decided what replaces what.
            o.conflict = ConflictPolicy::Overwrite;
            o.permanent_delete = plan.deletion_policy() != &DeletionPolicy::RecycleBin;
            o.non_interactive = true;
            o.assume_yes = true;
            o.limit_bps = opts.limit_bps;
            o.max_connections = opts.max_connections;
        });
        spec.expected = steps.iter().map(|s| s.expected.clone()).collect();
        let id = engine.submit(spec).await?;
        report.engine_job = Some(id);
        let view = {
            let wait = engine.wait(id);
            tokio::pin!(wait);
            let mut beat = tokio::time::interval(Duration::from_secs(opts.lock.heartbeat_secs.max(1)));
            beat.tick().await;
            loop {
                tokio::select! {
                    v = &mut wait => break v?,
                    _ = beat.tick() => lock.heartbeat(opts.lock.now_ms).await,
                }
            }
        };
        report.job_state = Some(view.state);

        // Items come back in the order the actions went in.
        let mut states: Vec<(ItemState, Option<String>)> = Vec::with_capacity(steps.len());
        loop {
            let page = engine.items(id, states.len() as u64, 1000)?;
            if page.is_empty() {
                break;
            }
            states.extend(page.into_iter().map(|i| (i.state, i.error)));
        }
        // Per row: how many steps it has, and how many are done.
        let mut tally: HashMap<u32, (u32, u32)> = HashMap::new();
        for (n, s) in steps.iter().enumerate() {
            let t = tally.entry(s.row).or_default();
            t.0 += 1;
            match states.get(n) {
                Some((ItemState::Done, _)) => t.1 += 1,
                Some((ItemState::Failed, e)) => report.failed.push(Problem {
                    path: step_path(plan, s),
                    message: e.clone().unwrap_or_else(|| "The operation failed.".into()),
                }),
                Some((ItemState::Skipped, e)) => report.skipped.push(Problem {
                    path: step_path(plan, s),
                    message: e.clone().unwrap_or_else(|| "Skipped.".into()),
                }),
                _ => {}
            }
        }
        // A row of several steps that stopped for one reason is one problem.
        let mut told = HashSet::new();
        report.skipped.retain(|p| told.insert((p.path.clone(), p.message.clone())));
        done_rows = tally.into_iter().filter(|(_, (all, done))| all == done).map(|(r, _)| r).collect();
        done_rows.sort_unstable();
        report.completed = done_rows.len() as u64;
    }

    if let (Some(db), Some(pair_id)) = (state, plan.state_pair) {
        record_state(db, pair_id, sides, &done_rows).await?;
        if report.is_complete() {
            db.set_last_sync_ms(pair_id, now_ms())?;
        }
        if job.state_beside_data && !plan.left.root_missing {
            // The copy beside the data is a convenience; failing to write it does not fail the run.
            if let Err(e) = db.export_beside(pair_id, plan.fold_case, sides.left.as_ref(), &plan.pair.left.path).await {
                report.warnings.push(format!("The synchronization state could not be saved beside the data: {e}"));
            }
        }
    }

    if opts.prune_versions
        && let DeletionPolicy::Versioning { folder, keep } = plan.deletion_policy()
        && !keep.is_unlimited()
    {
        match prune_versions(engine, folder, keep, now_ms()).await {
            Ok(n) => report.versions_pruned = n,
            Err(e) => report.warnings.push(format!("Old versions could not be cleaned up: {e}")),
        }
    }
    Ok(report)
}

/// Which files in a versions folder the retention rules remove (SYNC-10).
/// `files` are paths relative to the versions folder.
pub fn versions_to_prune<'a>(files: impl IntoIterator<Item = &'a str>, keep: &Retention, now_ms: i64) -> Vec<&'a str> {
    // Original name -> its versions as (time, path).
    let mut groups: HashMap<String, Vec<(i64, &str)>> = HashMap::new();
    for path in files {
        let (dir, name) = match path.rfind('/') {
            Some(i) => (&path[..=i], &path[i + 1..]),
            None => ("", path),
        };
        // `name (2026-12-18 14.30.55.123).ext`
        let Some(open) = name.rfind(" (") else { continue };
        let Some(close) = name[open..].find(')').map(|i| open + i) else { continue };
        let Some(time) = parse_stamp(&name[open + 2..close]) else { continue };
        let original = format!("{dir}{}{}", &name[..open], &name[close + 1..]);
        groups.entry(original).or_default().push((time, path));
    }
    let mut out = Vec::new();
    for versions in groups.values_mut() {
        versions.sort_unstable_by(|a, b| b.cmp(a));
        for (k, (time, path)) in versions.iter().enumerate() {
            let k = k as u64;
            let too_many = keep.max_count.is_some_and(|m| k >= u64::from(m));
            let too_old = keep.max_age_days.is_some_and(|d| now_ms - time > i64::from(d) * DAY_MS)
                && k >= u64::from(keep.min_count.unwrap_or(0));
            if too_many || too_old {
                out.push(*path);
            }
        }
    }
    out.sort_unstable();
    out
}

/// Apply the retention rules to a versions folder. Returns how many old versions were removed.
pub async fn prune_versions(engine: &Engine, folder: &Location, keep: &Retention, now_ms: i64) -> Result<u64> {
    if keep.is_unlimited() {
        return Ok(0);
    }
    let backend = engine.backend(&folder.remote).await?;
    let entries = match ls_vfs::list_all(backend.as_ref(), &folder.path, true).await {
        Ok(e) => e,
        Err(e) if e.kind == ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e.into()),
    };
    let rels: Vec<String> = entries
        .iter()
        .filter(|e| e.is_file())
        .filter_map(|e| e.path.strip_prefix(&folder.path))
        .map(|p| p.as_str().to_string())
        .collect();
    let doomed = versions_to_prune(rels.iter().map(String::as_str), keep, now_ms);
    if doomed.is_empty() {
        return Ok(0);
    }
    let mut actions = Vec::with_capacity(doomed.len());
    for rel in doomed {
        actions.push((1, Action::Delete { at: folder.join(rel)?, is_dir: false }));
    }
    let spec = JobSpec::batch("Remove old versions", actions).with(|o| {
        o.permanent_delete = true;
        o.non_interactive = true;
        o.assume_yes = true;
    });
    let id = engine.submit(spec).await?;
    let view = engine.wait(id).await?;
    Ok(view.done_items)
}

/// Compare one folder pair of a job, using the engine's connections.
pub async fn compare_pair(
    engine: &Engine,
    job: &SyncJob,
    pair: &FolderPair,
    state: Option<&StateDb>,
    opts: &CompareOptions,
    progress: &ProgressFn<'_>,
    cancel: &CancellationToken,
) -> Result<Comparison> {
    let left = engine.backend(&pair.left.remote).await?;
    let right = engine.backend(&pair.right.remote).await?;
    compare(job, pair, left, right, state, opts, progress, cancel).await
}

/// Compare and plan every pair of a job. Nothing is changed.
pub async fn plan_job(
    engine: &Engine,
    job: &SyncJob,
    state: Option<&StateDb>,
    opts: &CompareOptions,
    progress: &ProgressFn<'_>,
    cancel: &CancellationToken,
) -> Result<Vec<Plan>> {
    job.validate()?;
    let mut plans = Vec::with_capacity(job.pairs.len());
    for pair in &job.pairs {
        let cmp = compare_pair(engine, job, pair, state, opts, progress, cancel).await?;
        plans.push(plan(&cmp, job));
    }
    Ok(plans)
}

/// `--dry-run`: what a synchronization would do, per folder pair (SYNC-6).
pub async fn dry_run(
    engine: &Engine,
    job: &SyncJob,
    state: Option<&StateDb>,
    opts: &CompareOptions,
    progress: &ProgressFn<'_>,
    cancel: &CancellationToken,
) -> Result<Vec<PlanSummary>> {
    let plans = plan_job(engine, job, state, opts, progress, cancel).await?;
    Ok(plans.iter().map(|p| p.summary(&job.guard)).collect())
}

/// Compare, plan and run a whole job without a preview (CLI and scheduled runs).
///
/// All pairs are compared first; if any guard would stop, nothing is changed
/// and [`SyncError::Guard`] is returned (unless `run.override_guard`).
pub async fn sync_job(
    engine: &Engine,
    job: &SyncJob,
    state: Option<&StateDb>,
    compare_opts: &CompareOptions,
    run_opts: &RunOptions,
    progress: &ProgressFn<'_>,
    cancel: &CancellationToken,
) -> Result<Vec<SyncReport>> {
    let plans = plan_job(engine, job, state, compare_opts, progress, cancel).await?;
    if !run_opts.override_guard
        && let Some(stop) = plans.iter().find_map(|p| p.guard(&job.guard))
    {
        return Err(SyncError::Guard(stop));
    }
    let mut reports = Vec::with_capacity(plans.len());
    for p in &plans {
        if cancel.is_cancelled() {
            return Err(SyncError::Cancelled);
        }
        reports.push(run(engine, job, p, state, run_opts).await?);
    }
    Ok(reports)
}
