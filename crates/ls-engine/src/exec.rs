//! Running a job: phases, lanes, conflicts, transfers and deletes.

use crate::engine::{CANCEL, GUARD_PREFIX, Inner, ItemCtl, JobCtl, PAUSE, SHUTDOWN};
use crate::journal::ItemRow;
use crate::model::*;
use futures::StreamExt;
use ls_backends::{HttpBackend, HttpOptions};
use ls_vfs::{DeleteItem, DynBackend, Entry, Error, ErrorKind, Result, VPath, WriteOptions, stat_opt};
use ls_xfer::limit::Limiter;
use ls_xfer::{Progress, ProgressSink, ResumeState, TransferOptions, TransferOutcome, TransferSpec, transfer_file};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinSet;

/// How one item ended.
pub(crate) struct ItemEnd {
    pub state: ItemState,
    pub error: Option<String>,
    pub outcome: Option<ItemOutcome>,
    pub keep_resume: bool,
    /// Actual size, when it turned out to differ from the planned one.
    pub size: Option<u64>,
}

impl ItemEnd {
    pub fn done() -> Self {
        Self { state: ItemState::Done, error: None, outcome: None, keep_resume: false, size: None }
    }
    pub fn skipped(why: impl Into<String>) -> Self {
        Self { state: ItemState::Skipped, error: Some(why.into()), outcome: None, keep_resume: false, size: None }
    }
    pub fn failed(msg: impl Into<String>) -> Self {
        Self { state: ItemState::Failed, error: Some(msg.into()), outcome: None, keep_resume: false, size: None }
    }
    pub fn transferred(o: &TransferOutcome) -> Self {
        Self {
            state: ItemState::Done,
            error: None,
            outcome: Some(ItemOutcome {
                strategy: Some(o.strategy),
                why: o.why.clone(),
                verified: Some(o.verified),
                seconds: o.seconds,
                connections_peak: o.connections_peak,
            }),
            keep_resume: false,
            size: Some(o.entry.size),
        }
    }
    /// Classify an error, taking into account why the item was stopped.
    pub fn from_error(e: Error, ctl: &JobCtl, ic: &ItemCtl) -> Self {
        match e.kind {
            ErrorKind::Cancelled => {
                if ic.pause.load(Ordering::SeqCst) {
                    return Self {
                        state: ItemState::Paused,
                        error: None,
                        outcome: None,
                        keep_resume: true,
                        size: None,
                    };
                }
                match ctl.intent.load(Ordering::SeqCst) {
                    CANCEL => {
                        Self { state: ItemState::Cancelled, error: None, outcome: None, keep_resume: false, size: None }
                    }
                    PAUSE | SHUTDOWN => {
                        Self { state: ItemState::Queued, error: None, outcome: None, keep_resume: true, size: None }
                    }
                    _ => Self::failed(e.to_string()),
                }
            }
            ErrorKind::LinkExpired => Self {
                state: ItemState::LinkExpired,
                error: Some(e.to_string()),
                outcome: None,
                keep_resume: true,
                size: None,
            },
            _ => {
                let keep = e.is_retryable();
                Self {
                    state: ItemState::Failed,
                    error: Some(e.to_string()),
                    outcome: None,
                    keep_resume: keep,
                    size: None,
                }
            }
        }
    }
}

pub(crate) async fn run_job(inner: Arc<Inner>, mut job: JobView, ctl: Arc<JobCtl>) {
    let id = job.id;
    let res = run_job_inner(&inner, &mut job, &ctl).await;
    ctl.stats_live.store(false, Ordering::SeqCst);
    let intent = ctl.intent.load(Ordering::SeqCst);
    let (state, error) = match (intent, res) {
        (SHUTDOWN, _) => return,
        (CANCEL, _) => {
            cancel_cleanup(&inner, id).await;
            (JobState::Cancelled, None)
        }
        (PAUSE, _) => {
            if ctl.requeue.load(Ordering::SeqCst) {
                (JobState::Queued, None)
            } else {
                (JobState::Paused, None)
            }
        }
        (_, Err(e)) => (JobState::Failed, Some(e.to_string())),
        (_, Ok(())) => final_state(&inner, id),
    };
    let _ = inner.journal.set_job_state(id, state, error.as_deref());
    if state == JobState::Queued {
        inner.wake.notify_one();
    }
}

fn final_state(inner: &Inner, id: JobId) -> (JobState, Option<String>) {
    let s = match inner.journal.stats(id) {
        Ok(s) => s,
        Err(e) => return (JobState::Failed, Some(e.to_string())),
    };
    if s.expired_items > 0 {
        return (
            JobState::NeedsAttention,
            Some("The download link has expired. Supply a new link to continue.".into()),
        );
    }
    if s.paused_items > 0 || s.queued_items > 0 {
        return (JobState::Paused, None);
    }
    if s.failed_items == 0 {
        return (JobState::Done, None);
    }
    let first = inner
        .journal
        .items_in_state(id, ItemState::Failed, 1)
        .ok()
        .and_then(|v| v.into_iter().next())
        .and_then(|r| r.view.error);
    if s.done_items == 0 { (JobState::Failed, first) } else { (JobState::PartlyFailed, first) }
}

/// After a cancel: remove partial files and mark what never ran.
pub(crate) async fn cancel_cleanup(inner: &Arc<Inner>, id: JobId) {
    if let Ok(rows) = inner.journal.items_with_partials(id) {
        for r in rows {
            if r.view.state == ItemState::Failed {
                continue;
            }
            if let (Some(dst), Some(resume)) = (&r.view.dst, &r.resume)
                && let Ok(b) = inner.backend(&dst.remote).await
            {
                discard_partial(&b, &dst.path, resume).await;
            }
        }
    }
    let _ = inner.journal.restate_items(
        id,
        &[ItemState::Queued, ItemState::Paused, ItemState::LinkExpired, ItemState::Running],
        ItemState::Cancelled,
        true,
    );
}

/// Remove the temp file or unfinished upload an interrupted transfer left.
pub(crate) async fn discard_partial(b: &DynBackend, path: &VPath, resume: &ResumeState) {
    let Some(token) = resume.writer.clone() else { return };
    let o = WriteOptions { size: Some(resume.size), resume: Some(token), overwrite: true, ..Default::default() };
    if let Ok(w) = b.begin_write(path, o).await {
        let _ = w.abort(false).await;
    }
}

async fn run_job_inner(inner: &Arc<Inner>, job: &mut JobView, ctl: &Arc<JobCtl>) -> Result<()> {
    let id = job.id;
    if !job.scan_done {
        loop {
            inner.journal.clear_items(id)?;
            inner.journal.set_job_state(id, JobState::Scanning, None)?;
            inner.emit_job(id);
            let out = tokio::select! {
                r = crate::scan::scan(inner, job, ctl) => r?,
                _ = ctl.stop.cancelled() => return Err(Error::cancelled()),
            };
            if out.convert_to_copy {
                job.spec.kind = JobKind::Copy;
                job.kind = JobKind::Copy;
                job.spec.label = job.spec.label.replacen("Move ", "Copy ", 1);
                inner.journal.set_job_spec(id, &job.spec)?;
                continue;
            }
            job.move_method = out.method;
            confirm_emulated(inner, job, ctl).await?;
            inner.journal.set_scan_done(id, out.method)?;
            job.scan_done = true;
            break;
        }
    }
    check_free_space(inner, id).await?;

    inner.journal.set_job_state(id, JobState::Running, None)?;
    *ctl.stats.lock().unwrap() = inner.journal.stats(id)?;
    ctl.stats_live.store(true, Ordering::SeqCst);
    inner.emit_job(id);

    let ticker = {
        let (inner, ctl) = (inner.clone(), ctl.clone());
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(300)).await;
                if ctl.dirty.swap(false, Ordering::Relaxed) {
                    inner.emit_job(ctl.id);
                }
            }
        })
    };
    let job = Arc::new(job.clone());
    let mut result = Ok(());
    loop {
        if ctl.stop.is_cancelled() {
            break;
        }
        let phases = match inner.journal.pending_phases(id) {
            Ok(p) => p,
            Err(e) => {
                result = Err(e);
                break;
            }
        };
        let Some(&phase) = phases.first() else { break };
        match run_phase(inner, &job, ctl, phase).await {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) => {
                result = Err(e);
                break;
            }
        }
    }
    ticker.abort();
    if result.is_ok() && !ctl.stop.is_cancelled() {
        // Every task of the job has ended, so an item still marked running lost its task.
        let n = inner.journal.restate_items(id, &[ItemState::Running], ItemState::Failed, false)?;
        if n > 0 {
            tracing::error!(job = id, items = n, "items ended without a result");
        }
    }
    result
}

/// REN-10: confirm large emulated moves before the first change.
async fn confirm_emulated(inner: &Arc<Inner>, job: &JobView, ctl: &JobCtl) -> Result<()> {
    let Some(method) = job.move_method else { return Ok(()) };
    if job.kind != JobKind::Move || method == ls_vfs::ops::MoveMethod::NativeRename || ctl.options.assume_yes {
        return Ok(());
    }
    let (objects, bytes) = inner.journal.move_objects(job.id)?;
    let limit = inner.settings.read().unwrap().confirm_emulated_over;
    if objects <= limit {
        return Ok(());
    }
    if ctl.options.non_interactive {
        return Err(Error::other(format!(
            "{GUARD_PREFIX}this move is carried out as {} for {objects} objects; confirm it with --yes",
            method.describe()
        )));
    }
    inner.journal.set_job_state(job.id, JobState::NeedsAttention, None)?;
    inner.emit_job(job.id);
    let kind = QuestionKind::ConfirmEmulated { objects, bytes, method, transfers_data: method.transfers_data() };
    let a = inner.ask(job.id, None, kind, vec![Choice::Continue, Choice::Cancel], false, &ctl.stop).await?;
    if a.choice != Choice::Continue {
        ctl.cancel_all();
        return Err(Error::cancelled());
    }
    Ok(())
}

/// SAFE-6.
async fn check_free_space(inner: &Arc<Inner>, id: JobId) -> Result<()> {
    for (sample, need) in inner.journal.pending_bytes_by_dst(id)? {
        if need == 0 {
            continue;
        }
        let Ok(b) = inner.backend(&sample.remote).await else { continue };
        let at = sample.parent().map(|p| p.path).unwrap_or_else(VPath::root);
        if let Ok(Some(free)) = b.free_space(&at).await
            && free < need
        {
            return Err(Error::new(
                ErrorKind::NoSpace,
                format!(
                    "not enough free space on {}: {} needed, {} available",
                    b.display_name(),
                    human(need),
                    human(free)
                ),
            ));
        }
    }
    Ok(())
}

pub(crate) fn human(n: u64) -> String {
    const U: [&str; 5] = ["bytes", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 { format!("{n} bytes") } else { format!("{v:.1} {}", U[i]) }
}

async fn run_phase(inner: &Arc<Inner>, job: &Arc<JobView>, ctl: &Arc<JobCtl>, phase: i32) -> Result<usize> {
    let mut set: JoinSet<()> = JoinSet::new();
    let del_sem = Arc::new(Semaphore::new(4));
    let threshold = inner.settings.read().unwrap().segment_threshold;
    let mut after = 0;
    let mut n = 0usize;
    'outer: loop {
        let rows = inner.journal.next_items(job.id, phase, after, 256)?;
        if rows.is_empty() {
            break;
        }
        let mut i = 0;
        while i < rows.len() {
            if ctl.stop.is_cancelled() {
                break 'outer;
            }
            let row = rows[i].clone();
            after = row.view.id;
            match row.view.op {
                Op::Mkdir | Op::Rmdir | Op::NativeRename | Op::Trash => {
                    // Order matters for these (parents before children), so they run one at a time.
                    run_item(inner.clone(), job.clone(), ctl.clone(), row).await;
                    n += 1;
                    i += 1;
                }
                Op::Delete => {
                    let remote = row.view.src.as_ref().map(|l| l.remote.clone()).unwrap_or_default();
                    let cap = match inner.backend(&remote).await {
                        Ok(b) => b.capabilities().delete_batch.clamp(1, 1000),
                        Err(_) => 1,
                    };
                    let mut batch = vec![row];
                    let mut j = i + 1;
                    while j < rows.len()
                        && batch.len() < cap
                        && rows[j].view.op == Op::Delete
                        && rows[j].view.src.as_ref().map(|l| l.remote.as_str()) == Some(remote.as_str())
                    {
                        batch.push(rows[j].clone());
                        j += 1;
                    }
                    after = batch.last().map(|r| r.view.id).unwrap_or(after);
                    n += batch.len();
                    i = j;
                    let Some(permit) = acquire(&del_sem, ctl).await else { break 'outer };
                    let (inner, ctl) = (inner.clone(), ctl.clone());
                    set.spawn(async move {
                        run_delete_batch(&inner, &ctl, batch).await;
                        drop(permit);
                    });
                }
                Op::Transfer | Op::MoveObject => {
                    let carries_data =
                        row.view.op == Op::Transfer || row.method == Some(ls_vfs::ops::MoveMethod::TransferDelete);
                    let sem = if carries_data && row.view.size >= threshold { &inner.large } else { &inner.small };
                    let Some(permit) = acquire(sem, ctl).await else { break 'outer };
                    let (inner, job, ctl) = (inner.clone(), job.clone(), ctl.clone());
                    set.spawn(async move {
                        run_item(inner, job, ctl, row).await;
                        drop(permit);
                    });
                    n += 1;
                    i += 1;
                }
            }
            while set.try_join_next().is_some() {}
        }
    }
    while set.join_next().await.is_some() {}
    Ok(n)
}

async fn acquire(sem: &Arc<Semaphore>, ctl: &JobCtl) -> Option<OwnedSemaphorePermit> {
    tokio::select! {
        p = sem.clone().acquire_owned() => p.ok(),
        _ = ctl.stop.cancelled() => None,
    }
}

/// Mark an item as running and register its controls.
pub(crate) fn begin_item(inner: &Inner, ctl: &JobCtl, row: &ItemRow) -> ItemCtl {
    let ic = ItemCtl {
        token: ctl.stop.child_token(),
        discard: Arc::new(AtomicBool::new(ctl.intent.load(Ordering::SeqCst) == CANCEL)),
        pause: Arc::new(AtomicBool::new(false)),
    };
    ctl.items.lock().unwrap().insert(row.view.id, ic.clone());
    let _ = inner.journal.set_item_running(row.view.id);
    {
        let mut s = ctl.stats.lock().unwrap();
        s.done_bytes = s.done_bytes.saturating_sub(row.view.bytes_done);
    }
    ctl.live.lock().unwrap().insert(row.view.id, (row.view.bytes_done, 0.0));
    let mut v = row.view.clone();
    v.state = ItemState::Running;
    v.error = None;
    inner.emit(Event::Item(Box::new(v)));
    ic
}

/// Record how an item ended and update the job's totals.
pub(crate) fn end_item(inner: &Inner, ctl: &JobCtl, row: &ItemRow, end: ItemEnd) {
    let id = row.view.id;
    ctl.items.lock().unwrap().remove(&id);
    let live_bytes = ctl.live.lock().unwrap().remove(&id).map(|v| v.0).unwrap_or(0);
    let planned = row.view.size;
    let size = end.size.unwrap_or(planned);
    let bytes_done = match end.state {
        ItemState::Done => Some(size),
        _ if end.keep_resume => None,
        _ => Some(0),
    };
    if end.size.is_some_and(|s| s != planned) {
        let _ = inner.journal.set_item_size(id, size);
    }
    let _ = inner.journal.finish_item(
        id,
        end.state,
        end.error.as_deref(),
        end.outcome.as_ref(),
        bytes_done,
        end.keep_resume,
    );
    {
        let mut s = ctl.stats.lock().unwrap();
        s.queued_items = s.queued_items.saturating_sub(1);
        let kept = if end.keep_resume { live_bytes } else { 0 };
        match end.state {
            ItemState::Done => {
                s.done_items += 1;
                s.done_bytes += size;
                s.total_bytes = (s.total_bytes + size).saturating_sub(planned);
            }
            ItemState::Failed => {
                s.failed_items += 1;
                s.done_bytes += kept;
            }
            ItemState::Skipped => {
                s.skipped_items += 1;
                s.total_bytes = s.total_bytes.saturating_sub(planned);
            }
            ItemState::Cancelled => s.cancelled_items += 1,
            ItemState::Paused => {
                s.paused_items += 1;
                s.done_bytes += kept;
            }
            ItemState::LinkExpired => {
                s.expired_items += 1;
                s.done_bytes += kept;
            }
            ItemState::Queued | ItemState::Running => {
                s.queued_items += 1;
                s.done_bytes += kept;
            }
        }
    }
    ctl.dirty.store(true, Ordering::Relaxed);
    let mut v = row.view.clone();
    v.state = end.state;
    v.error = end.error;
    v.size = size;
    if end.outcome.is_some() {
        v.outcome = end.outcome;
    }
    if let Some(b) = bytes_done {
        v.bytes_done = b;
    } else {
        v.bytes_done = live_bytes;
    }
    if v.op == Op::MoveObject && v.state == ItemState::Done {
        v.move_step = Some(MoveStep::Done);
    }
    inner.emit(Event::Item(Box::new(v)));
}

/// SYNC-6: look at what an item is about to move or delete, just before it
/// does. Returns how the item ends if it must not run. Transfers check for
/// themselves, with the lookups they make anyway.
async fn check_expected(inner: &Arc<Inner>, row: &mut ItemRow) -> Result<Option<ItemEnd>> {
    let Some(x) = row.expected.clone() else { return Ok(None) };
    let deletes = matches!(row.view.op, Op::Trash | Op::Delete);
    if !deletes && !matches!(row.view.op, Op::MoveObject | Op::NativeRename) {
        return Ok(None);
    }
    // A move that got going compares against what it recorded then.
    if row.resume.is_some() || row.view.move_step.is_some_and(|s| s > MoveStep::Planned) {
        return Ok(None);
    }
    let changed = Ok(Some(ItemEnd::skipped(CHANGED_SINCE_PREVIEW)));
    if let Some(seen) = &x.source {
        let src = need(&row.view.src, "source")?;
        match stat_opt(inner.backend(&src.remote).await?.as_ref(), &src.path).await? {
            None if deletes => return Ok(Some(ItemEnd::done())),
            // An earlier run may have moved it just before it was stopped.
            None if row.attempts > 0 => return Ok(None),
            Some(e) if seen.is(&e) => row.src_entry = Some(e),
            _ => return changed,
        }
    }
    if let Some(t) = &x.target {
        let dst = need(&row.view.dst, "destination")?;
        let there = stat_opt(inner.backend(&dst.remote).await?.as_ref(), &dst.path).await?;
        if !t.is(there.as_ref()) {
            return changed;
        }
    }
    Ok(None)
}

async fn run_item(inner: Arc<Inner>, job: Arc<JobView>, ctl: Arc<JobCtl>, mut row: ItemRow) {
    let ic = begin_item(&inner, &ctl, &row);
    let early = match check_expected(&inner, &mut row).await {
        Ok(None) => None,
        Ok(Some(end)) => Some(end),
        Err(e) => Some(ItemEnd::from_error(e, &ctl, &ic)),
    };
    if let Some(end) = early {
        return end_item(&inner, &ctl, &row, end);
    }
    let res = match row.view.op {
        Op::Transfer => exec_transfer(&inner, &job, &ctl, &ic, &row).await,
        Op::MoveObject => crate::moves::exec_move_object(&inner, &job, &ctl, &ic, &row).await,
        Op::NativeRename => crate::moves::exec_native_rename(&inner, &ctl, &ic, &row).await,
        Op::Mkdir => exec_mkdir(&inner, &row).await,
        Op::Rmdir => exec_rmdir(&inner, &job, &row).await,
        Op::Trash => exec_trash(&inner, &row).await,
        Op::Delete => Err(Error::other("deletes run in batches")),
    };
    let end = match res {
        Ok(end) => end,
        Err(e) => ItemEnd::from_error(e, &ctl, &ic),
    };
    end_item(&inner, &ctl, &row, end);
}

fn need<'a>(l: &'a Option<Location>, what: &str) -> Result<&'a Location> {
    l.as_ref().ok_or_else(|| Error::other(format!("journal entry has no {what}")))
}

async fn exec_mkdir(inner: &Arc<Inner>, row: &ItemRow) -> Result<ItemEnd> {
    let dst = need(&row.view.dst, "destination")?;
    inner.backend(&dst.remote).await?.mkdir(&dst.path).await?;
    Ok(ItemEnd::done())
}

async fn exec_rmdir(inner: &Arc<Inner>, job: &JobView, row: &ItemRow) -> Result<ItemEnd> {
    let src = need(&row.view.src, "source")?;
    let b = inner.backend(&src.remote).await?;
    let r = b.delete(&[DeleteItem::dir(src.path.clone())]).await.into_iter().next().unwrap_or(Ok(()));
    match r {
        Ok(()) => Ok(ItemEnd::done()),
        // Folders that exist only as a prefix have nothing to remove (VFS-1).
        Err(e) if e.kind == ErrorKind::NotFound => Ok(ItemEnd::done()),
        // After a move, a folder that still holds something is left alone.
        Err(e) if job.kind == JobKind::Move => Ok(ItemEnd::skipped(format!("left in place: {e}"))),
        Err(_) if job.kind == JobKind::Batch && holds_something(&b, &src.path).await => {
            Ok(ItemEnd::skipped("The folder was left in place because it still holds something."))
        }
        Err(e) => Err(e),
    }
}

async fn holds_something(b: &DynBackend, p: &VPath) -> bool {
    let mut s = b.list(p, false);
    while let Some(batch) = s.next().await {
        match batch {
            Ok(v) if v.is_empty() => {}
            Ok(_) => return true,
            Err(_) => return false,
        }
    }
    false
}

async fn exec_trash(inner: &Arc<Inner>, row: &ItemRow) -> Result<ItemEnd> {
    let src = need(&row.view.src, "source")?;
    let b = inner.backend(&src.remote).await?;
    let item = DeleteItem { path: src.path.clone(), is_dir: row.is_dir, permanent: false };
    b.delete(&[item]).await.into_iter().next().unwrap_or(Ok(()))?;
    Ok(ItemEnd::done())
}

async fn run_delete_batch(inner: &Arc<Inner>, ctl: &Arc<JobCtl>, batch: Vec<ItemRow>) {
    let begun: Vec<(ItemRow, ItemCtl)> = batch
        .into_iter()
        .map(|r| {
            let ic = begin_item(inner, ctl, &r);
            (r, ic)
        })
        .collect();
    let mut checked = futures::stream::iter(begun)
        .map(|(mut row, ic)| async move {
            let end = check_expected(inner, &mut row).await;
            (row, ic, end)
        })
        .buffered(16);
    let (mut batch, mut ics) = (vec![], vec![]);
    while let Some((row, ic, end)) = checked.next().await {
        match end {
            Ok(None) => {
                batch.push(row);
                ics.push(ic);
            }
            Ok(Some(end)) => end_item(inner, ctl, &row, end),
            Err(e) => end_item(inner, ctl, &row, ItemEnd::from_error(e, ctl, &ic)),
        }
    }
    drop(checked);
    if batch.is_empty() {
        return;
    }
    let remote = batch[0].view.src.as_ref().map(|l| l.remote.clone()).unwrap_or_default();
    let results: Vec<Result<()>> = match inner.backend(&remote).await {
        Err(e) => batch.iter().map(|_| Err(e.clone())).collect(),
        Ok(b) => {
            let items: Vec<DeleteItem> = batch
                .iter()
                .map(|r| DeleteItem::file(r.view.src.as_ref().map(|l| l.path.clone()).unwrap_or_else(VPath::root)))
                .collect();
            if items.iter().any(|i| i.path.is_root()) {
                batch.iter().map(|_| Err(Error::other("journal entry has no source"))).collect()
            } else {
                let mut r = b.delete(&items).await;
                r.resize_with(batch.len(), || Err(Error::other("the server did not report a result")));
                r
            }
        }
    };
    for ((row, ic), r) in batch.iter().zip(ics.iter()).zip(results) {
        let end = match r {
            Ok(()) => ItemEnd::done(),
            // Already gone: the goal is met.
            Err(e) if e.kind == ErrorKind::NotFound => ItemEnd::done(),
            Err(e) => ItemEnd::from_error(e, ctl, ic),
        };
        end_item(inner, ctl, row, end);
    }
}

pub(crate) async fn http_backend(inner: &Inner, ctl: &JobCtl) -> Result<HttpBackend> {
    let mut g = ctl.http.lock().await;
    if let Some(b) = &*g {
        return Ok(b.clone());
    }
    let job = inner.journal.job_bare(ctl.id)?.ok_or_else(|| Error::not_found("job"))?;
    let u = job.spec.url.ok_or_else(|| Error::other("this job has no link"))?;
    let b = HttpBackend::new(
        &u.url,
        HttpOptions {
            headers: u.headers,
            cookies: u.cookies,
            referer: u.referer,
            user_agent: u.user_agent,
            username: u.username,
            password: u.password,
            // XFER-11: remember per host whether HTTP/3 was worth it.
            h3_cache_file: inner.journal.dir().map(|d| d.join("h3-hosts.json")),
            ..Default::default()
        },
    )?;
    *g = Some(b.clone());
    Ok(b)
}

pub(crate) enum Resolved {
    Go { overwrite: bool, dst: Location },
    Skip(String),
}

/// UI-9 / REN-6: decide what to do when the destination already exists.
pub(crate) async fn resolve_conflict(
    inner: &Arc<Inner>,
    ctl: &JobCtl,
    row: &ItemRow,
    src: &Entry,
    dst_b: &DynBackend,
    dst: &Location,
) -> Result<Resolved> {
    let Some(existing) = stat_opt(dst_b.as_ref(), &dst.path).await? else {
        return Ok(Resolved::Go { overwrite: false, dst: dst.clone() });
    };
    if existing.is_dir() {
        return Err(Error::new(ErrorKind::AlreadyExists, format!("a folder named {} is in the way", dst.name())));
    }
    let mut policy = *ctl.policy.lock().unwrap();
    if policy == ConflictPolicy::Ask {
        // One question at a time, so "apply to all" covers the items waiting behind it.
        let _g = ctl.ask_lock.lock().await;
        policy = *ctl.policy.lock().unwrap();
        if policy == ConflictPolicy::Ask {
            if ctl.options.non_interactive {
                return Err(Error::new(
                    ErrorKind::AlreadyExists,
                    format!("{dst} already exists (choose --overwrite, --update, --skip-existing or --rename)"),
                ));
            }
            let kind = QuestionKind::Conflict {
                src: Box::new(src.clone()),
                dst: Box::new(existing.clone()),
                dst_location: dst.clone(),
            };
            let choices = vec![
                Choice::Overwrite,
                Choice::OverwriteIfNewer,
                Choice::OverwriteIfSizeDiffers,
                Choice::Resume,
                Choice::Rename,
                Choice::Skip,
                Choice::Cancel,
            ];
            let a = inner.ask(ctl.id, Some(row.view.id), kind, choices, true, &ctl.stop).await?;
            policy = match a.choice {
                Choice::Overwrite => ConflictPolicy::Overwrite,
                Choice::OverwriteIfNewer => ConflictPolicy::OverwriteIfNewer,
                Choice::OverwriteIfSizeDiffers => ConflictPolicy::OverwriteIfSizeDiffers,
                Choice::Resume => ConflictPolicy::Resume,
                Choice::Rename => ConflictPolicy::Rename,
                Choice::Skip => ConflictPolicy::Skip,
                _ => {
                    ctl.cancel_all();
                    return Err(Error::cancelled());
                }
            };
            if a.apply_to_all {
                *ctl.policy.lock().unwrap() = policy;
            }
        }
    }
    let go = Resolved::Go { overwrite: true, dst: dst.clone() };
    Ok(match policy {
        ConflictPolicy::Overwrite | ConflictPolicy::Ask => go,
        ConflictPolicy::OverwriteIfNewer => match (src.mtime_ms, existing.mtime_ms) {
            (Some(a), Some(b)) if a <= b + 2000 => Resolved::Skip("the existing file is not older".into()),
            _ => go,
        },
        ConflictPolicy::OverwriteIfSizeDiffers => {
            if src.size == existing.size {
                Resolved::Skip("a file of the same size already exists".into())
            } else {
                go
            }
        }
        ConflictPolicy::Resume => {
            if src.size == existing.size {
                Resolved::Skip("already complete".into())
            } else {
                go
            }
        }
        ConflictPolicy::Skip => Resolved::Skip("already exists".into()),
        ConflictPolicy::Rename => {
            let free = free_name(dst_b, dst).await?;
            inner.journal.set_item_dst(row.view.id, &free)?;
            Resolved::Go { overwrite: false, dst: free }
        }
    })
}

/// `name (2).ext`, `name (3).ext`, … until one is free.
async fn free_name(b: &DynBackend, dst: &Location) -> Result<Location> {
    let name = dst.name();
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s.to_string(), format!(".{e}")),
        _ => (name.to_string(), String::new()),
    };
    for n in 2..10_000 {
        let p = dst.path.with_name(&format!("{stem} ({n}){ext}"))?;
        if stat_opt(b.as_ref(), &p).await?.is_none() {
            return Ok(Location { remote: dst.remote.clone(), path: p });
        }
    }
    Err(Error::new(ErrorKind::AlreadyExists, format!("no free name found for {name}")))
}

struct ItemSink {
    inner: Arc<Inner>,
    ctl: Arc<JobCtl>,
    job: JobId,
    item: ItemId,
}

impl ProgressSink for ItemSink {
    fn progress(&self, p: &Progress) {
        self.ctl.live.lock().unwrap().insert(self.item, (p.bytes_done, p.rate_bps));
        self.ctl.dirty.store(true, Ordering::Relaxed);
        self.inner.emit(Event::Progress { job_id: self.job, item_id: self.item, progress: p.clone() });
    }
    fn checkpoint(&self, state: &ResumeState) {
        // SAFE-2: the writer has synced these ranges already.
        let _ = self.inner.journal.checkpoint_item(self.item, state);
    }
}

/// Run one file transfer with this job's limits, progress and checkpoints.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn do_transfer(
    inner: &Arc<Inner>,
    job: &JobView,
    ctl: &Arc<JobCtl>,
    ic: &ItemCtl,
    row: &ItemRow,
    src_b: DynBackend,
    src_remote: Option<&str>,
    src_path: VPath,
    src_entry: Option<Entry>,
    dst_b: DynBackend,
    dst: &Location,
    overwrite: bool,
) -> Result<TransferOutcome> {
    let s = inner.settings.read().unwrap().clone();
    let mut max = job.spec.options.max_connections.unwrap_or(s.max_connections).clamp(1, 32);
    let mut names: Vec<&str> = vec![dst.remote.as_str()];
    if let Some(r) = src_remote {
        names.push(r);
    }
    names.sort();
    names.dedup();
    // XFER-20: per-endpoint limits. Taken in name order so two transfers cannot deadlock.
    let mut permits = vec![];
    for n in &names {
        if let Some(cap) = s.endpoint_connections.get(*n) {
            max = max.min((*cap).max(1));
        }
        if let Some(sem) = inner.endpoint_sem(n) {
            let p = tokio::select! {
                p = sem.acquire_owned() => p.map_err(|_| Error::cancelled())?,
                _ = ic.token.cancelled() => return Err(Error::cancelled()),
            };
            permits.push(p);
        }
    }
    let mut limiter = Limiter::none().with(ctl.bucket.clone());
    let src_local = src_remote == Some("");
    let dst_local = dst.remote.is_empty();
    if !src_local {
        limiter = limiter.with(inner.down.clone());
    }
    if !dst_local {
        limiter = limiter.with(inner.up.clone());
    }
    let opts = TransferOptions {
        segment_threshold: s.segment_threshold,
        min_split: s.min_split,
        initial_connections: s.initial_connections.clamp(1, max),
        max_connections: max,
        verify: job.spec.options.verify,
        overwrite,
        direct: job.spec.options.direct_write,
        limiter,
        cancel: ic.token.clone(),
        resume: row.resume.clone(),
        max_retries: s.retries,
        memory: inner.memory.clone(),
        keep_partial_on_cancel: true,
        discard: ic.discard.clone(),
        preserve_mtime: job.spec.options.preserve_mtime,
        retry_base_delay: s.retry_base_delay,
        ..Default::default()
    };
    let spec = TransferSpec { src: src_b, src_path, dst: dst_b, dst_path: dst.path.clone(), src_entry };
    let sink = Arc::new(ItemSink { inner: inner.clone(), ctl: ctl.clone(), job: job.id, item: row.view.id });
    let r = transfer_file(&spec, &opts, sink).await;
    drop(permits);
    r
}

async fn exec_transfer(
    inner: &Arc<Inner>,
    job: &JobView,
    ctl: &Arc<JobCtl>,
    ic: &ItemCtl,
    row: &ItemRow,
) -> Result<ItemEnd> {
    let dst = need(&row.view.dst, "destination")?.clone();
    let dst_b = inner.backend(&dst.remote).await?;
    let (src_b, src_remote, src_path): (DynBackend, Option<&str>, VPath) = match &row.view.src {
        Some(l) => (inner.backend(&l.remote).await?, Some(l.remote.as_str()), l.path.clone()),
        None => (Arc::new(http_backend(inner, ctl).await?), None, VPath::root()),
    };
    // What the scan saw is good for the first attempt only. A retry looks at
    // the source as it is now: an item that failed because its source changed
    // could otherwise never be retried. Neither is a scan enough where
    // listings lack the real time of a file: the copy would get a wrong one.
    let from_scan = row.attempts == 0 && src_b.lists_real_times();
    let mut src_entry = if from_scan { row.src_entry.clone() } else { None };
    let overwrite;
    let mut target = dst.clone();
    // SYNC-6. `there`: whether a file is replaced, if that has been settled here.
    let mut there = None;
    if let Some(x) = &row.expected {
        let mut same = true;
        if row.resume.is_none() {
            let now = stat_opt(src_b.as_ref(), &src_path).await?;
            same = now.as_ref().is_some_and(|e| x.source.as_ref().is_none_or(|s| s.is(e)));
            src_entry = now;
        }
        if same && let Some(t) = &x.target {
            let now = stat_opt(dst_b.as_ref(), &dst.path).await?;
            // An earlier run may have finished the file just before it was stopped.
            let ours = row.attempts > 0
                && matches!((&now, &src_entry), (Some(a), Some(b)) if a.is_file() && a.size == b.size && a.mtime_ms == b.mtime_ms);
            same = t.is(now.as_ref()) || ours;
            there = Some(now.is_some());
        }
        if !same {
            if let Some(r) = &row.resume {
                discard_partial(&dst_b, &dst.path, r).await;
            }
            return Ok(ItemEnd::skipped(CHANGED_SINCE_PREVIEW));
        }
    }
    // A transfer we already started owns its destination; otherwise look first.
    if let (None, Some(present)) = (&row.resume, there) {
        overwrite = present;
    } else if row.resume.is_none() {
        let entry = match &src_entry {
            Some(e) => e.clone(),
            None => {
                let e = src_b.stat(&src_path).await?;
                src_entry = Some(e.clone());
                e
            }
        };
        match resolve_conflict(inner, ctl, row, &entry, &dst_b, &dst).await? {
            Resolved::Skip(why) => return Ok(ItemEnd::skipped(why)),
            Resolved::Go { overwrite: o, dst } => {
                overwrite = o;
                target = dst;
            }
        }
    } else {
        // The resumed transfer re-checks the source against its pin itself.
        overwrite = true;
        src_entry = None;
    }
    if src_entry.as_ref().is_some_and(|e| e.is_dir()) {
        return Err(Error::other(format!("{} is a folder", src_path.name())));
    }
    let out = do_transfer(inner, job, ctl, ic, row, src_b, src_remote, src_path, src_entry, dst_b, &target, overwrite)
        .await?;
    // SEC-5: a file fetched from a link carries the OS "from the internet" marker.
    if row.view.src.is_none()
        && target.is_local()
        && let Some(u) = &job.spec.url
        && let Ok(os) = ls_backends::LocalBackend::whole_machine().os_path(&target.path)
        && let Err(e) = crate::origin::mark_downloaded(&os, &u.url)
    {
        tracing::debug!("could not mark {} as downloaded: {e}", target.path.name());
    }
    Ok(ItemEnd::transferred(&out))
}
