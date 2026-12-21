//! Rename and move on every backend (spec §6).
//!
//! An emulated move is a list of journaled per-object steps:
//! `planned → copied → verified → source deleted → done` (REN-2). Each step
//! is recorded after it happened, and every run starts by looking at what is
//! really there, so a journal that lags behind a crash is harmless.

use crate::engine::{Inner, ItemCtl, JobCtl};
use crate::exec::{ItemEnd, Resolved, do_transfer, resolve_conflict};
use crate::journal::ItemRow;
use crate::model::*;
use ls_vfs::ops::MoveMethod;
use ls_vfs::{DeleteItem, DynBackend, Entry, Error, ErrorKind, Result, VersionPin, stat_opt};
use ls_xfer::{NoSink, TransferOptions, TransferSpec, transfer_file};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

fn need<'a>(l: &'a Option<Location>, what: &str) -> Result<&'a Location> {
    l.as_ref().ok_or_else(|| Error::other(format!("journal entry has no {what}")))
}

/// Same content as far as the two listings can tell: size, and a checksum
/// when both sides report one of the same kind (REN-3, SAFE-3).
fn same_content(a: &Entry, b: &Entry) -> std::result::Result<(), String> {
    if a.size != b.size {
        return Err(format!("sizes differ ({} and {} bytes)", a.size, b.size));
    }
    if let (Some(x), Some(y)) = (&a.checksum, &b.checksum)
        && x.kind == y.kind
        && x.hex != y.hex
    {
        return Err("checksums differ".into());
    }
    Ok(())
}

/// Is `now` the file that was planned as `was`, or that file put back?
fn is_original(was: &Entry, now: &Entry) -> bool {
    let pin = VersionPin::from_entry(was);
    (!pin.is_empty() && pin.matches(now))
        || (now.is_file()
            && same_content(was, now).is_ok()
            && matches!((was.mtime_ms, now.mtime_ms), (Some(a), Some(b)) if (a - b).abs() < 2_000))
}

pub(crate) async fn exec_move_object(
    inner: &Arc<Inner>,
    job: &JobView,
    ctl: &Arc<JobCtl>,
    ic: &ItemCtl,
    row: &ItemRow,
) -> Result<ItemEnd> {
    let id = row.view.id;
    let src = need(&row.view.src, "source")?.clone();
    let mut dst = need(&row.view.dst, "destination")?.clone();
    let method = row.method.unwrap_or(MoveMethod::TransferDelete);
    let sb = inner.backend(&src.remote).await?;
    let db = inner.backend(&dst.remote).await?;
    let mut step = row.view.move_step.unwrap_or(MoveStep::Planned);
    // `attempts` counts earlier runs of this item.
    let resumed = row.attempts > 0 || step > MoveStep::Planned || row.resume.is_some();

    // On its first run a server-side copy needs no look at the source here: the
    // copy call itself refuses a source that is gone or no longer matches the pin.
    let src_now = match &row.src_entry {
        Some(e) if !resumed && method == MoveMethod::ServerCopyDelete && e.is_file() => Some(e.clone()),
        _ => sb.stat_object(&src.path).await?,
    };
    let Some(src_now) = src_now else {
        // The source is gone. If its copy is in place the move already happened.
        return match stat_opt(db.as_ref(), &dst.path).await? {
            Some(_) if resumed => {
                inner.journal.set_move_step(id, MoveStep::Done)?;
                Ok(ItemEnd::done())
            }
            _ => Err(Error::not_found(format!("{src} no longer exists"))),
        };
    };
    let pin = VersionPin::from_entry(row.src_entry.as_ref().unwrap_or(&src_now));
    let changed = || {
        Error::new(
            ErrorKind::Changed,
            format!("{} changed while it was being moved; both copies were kept", src.name()),
        )
    };

    let mut outcome = None;
    // The copy as its storage described it after copying, if this run made it.
    let mut copied: Option<Entry> = None;
    if step == MoveStep::Planned {
        if !pin.matches(&src_now) {
            return Err(Error::new(ErrorKind::Changed, format!("{} changed after the move was planned", src.name())));
        }
        let mut overwrite = false;
        if row.resume.is_none() {
            // REN-6: whatever has that name is not ours. An earlier run of this
            // item that got as far as writing there left its mark in the journal
            // first (`row.resume`), so a file of the right size alone proves nothing.
            if db.stat_object(&dst.path).await?.is_some() {
                match resolve_conflict(inner, ctl, row, &src_now, &db, &dst).await? {
                    Resolved::Skip(why) => return Ok(ItemEnd::skipped(why)),
                    Resolved::Go { overwrite: o, dst: d } => {
                        overwrite = o;
                        dst = d;
                    }
                }
            }
        } else {
            // This item already started on its destination: finish the job there.
            overwrite = true;
        }
        match method {
            MoveMethod::PerObjectMove | MoveMethod::NativeRename => {
                // One server-side operation: no duplicate ever exists.
                if let Err(e) = sb.native_rename(&src.path, &dst.path, overwrite).await {
                    let gone = stat_opt(sb.as_ref(), &src.path).await.ok().flatten().is_none();
                    let there = stat_opt(db.as_ref(), &dst.path).await.ok().flatten().is_some();
                    if !(gone && there) {
                        return Err(e);
                    }
                }
                inner.journal.set_move_step(id, MoveStep::Done)?;
                return Ok(ItemEnd::done());
            }
            MoveMethod::ServerCopyDelete => {
                // REN-2: journaled before the first change, so that a restart
                // (resume or roll back) knows the copy at the destination is ours.
                inner.journal.checkpoint_item(id, &started_mark(&pin, &src_now))?;
                if overwrite {
                    // The copy call has no overwrite switch; clear the name first.
                    let _ = db.delete(&[DeleteItem::file(dst.path.clone())]).await;
                }
                tokio::select! {
                    r = sb.server_copy(&src.path, &dst.path, &pin) => copied = Some(r?),
                    _ = ic.token.cancelled() => return Err(Error::cancelled()),
                }
            }
            MoveMethod::TransferDelete => {
                let o = do_transfer(
                    inner,
                    job,
                    ctl,
                    ic,
                    row,
                    sb.clone(),
                    Some(src.remote.as_str()),
                    src.path.clone(),
                    if row.resume.is_some() { None } else { Some(src_now.clone()) },
                    db.clone(),
                    &dst,
                    overwrite,
                )
                .await?;
                outcome = Some(ItemEnd::transferred(&o));
            }
        }
        step = MoveStep::Copied;
        inner.journal.set_move_step(id, step)?;
    }

    if step == MoveStep::Copied {
        // REN-3: the copy must be there and match before the source may go.
        let copy = match copied.take() {
            Some(e) => e,
            None => db.stat(&dst.path).await.map_err(|e| e.context("the copy could not be checked"))?,
        };
        if let Err(why) = same_content(&src_now, &copy) {
            return Err(Error::other(format!("the copy of {} does not match the original: {why}", src.name())));
        }
        step = MoveStep::Verified;
        inner.journal.set_move_step(id, step)?;
    }

    if step == MoveStep::Verified {
        if ic.token.is_cancelled() {
            return Err(Error::cancelled());
        }
        // REN-3: re-check the source immediately before deleting it.
        match sb.stat_object(&src.path).await? {
            None => {}
            Some(now) => {
                if !pin.matches(&now) {
                    return Err(changed());
                }
                let r = sb.delete(&[DeleteItem::file(src.path.clone())]).await.into_iter().next().unwrap_or(Ok(()));
                match r {
                    Ok(()) => {}
                    Err(e) if e.kind == ErrorKind::NotFound => {}
                    Err(e) => {
                        return Err(
                            e.context(format!("{} was copied, but the original could not be deleted", src.name()))
                        );
                    }
                }
            }
        }
        inner.journal.set_move_step(id, MoveStep::SourceDeleted)?;
    }
    inner.journal.set_move_step(id, MoveStep::Done)?;
    Ok(outcome.unwrap_or_else(ItemEnd::done))
}

/// What the journal holds for an item that has started to write its
/// destination without a resumable writer (a server-side copy).
fn started_mark(pin: &VersionPin, src: &Entry) -> ls_xfer::ResumeState {
    ls_xfer::ResumeState { pin: pin.clone(), size: src.size, completed: Vec::new(), writer: None }
}

fn case_only(a: &Location, b: &Location) -> bool {
    a.remote == b.remote && a.path != b.path && a.path.as_str().to_lowercase() == b.path.as_str().to_lowercase()
}

pub(crate) async fn exec_native_rename(
    inner: &Arc<Inner>,
    ctl: &JobCtl,
    _ic: &ItemCtl,
    row: &ItemRow,
) -> Result<ItemEnd> {
    let src = need(&row.view.src, "source")?.clone();
    let mut dst = need(&row.view.dst, "destination")?.clone();
    let b = inner.backend(&src.remote).await?;
    let src_now = match stat_opt(b.as_ref(), &src.path).await? {
        Some(e) => e,
        None => {
            // Already renamed by a run whose journal entry was lost.
            if row.attempts > 0 && stat_opt(b.as_ref(), &dst.path).await?.is_some() {
                return Ok(ItemEnd::done());
            }
            return Err(Error::not_found(format!("{src} no longer exists")));
        }
    };
    let same_object = case_only(&src, &dst) && b.capabilities().case_insensitive;
    let mut overwrite = false;
    if !same_object && let Some(existing) = stat_opt(b.as_ref(), &dst.path).await? {
        if src_now.is_dir() || existing.is_dir() {
            return Err(Error::new(
                ErrorKind::AlreadyExists,
                format!("{} already exists at the destination", dst.name()),
            ));
        }
        match resolve_conflict(inner, ctl, row, &src_now, &b, &dst).await? {
            Resolved::Skip(why) => return Ok(ItemEnd::skipped(why)),
            Resolved::Go { overwrite: o, dst: d } => {
                overwrite = o;
                dst = d;
            }
        }
    }
    if let Some(parent) = dst.path.parent()
        && !parent.is_root()
        && b.capabilities().real_directories
        && stat_opt(b.as_ref(), &parent).await?.is_none()
    {
        b.mkdir(&parent).await?;
    }
    match b.native_rename(&src.path, &dst.path, overwrite).await {
        Ok(()) => Ok(ItemEnd::done()),
        // REN-9: a case-only rename on a case-insensitive store goes through a temporary name.
        Err(e) if same_object && e.kind == ErrorKind::AlreadyExists => {
            let tmp = src.path.with_name(&format!("{}.{:08x}.lsrename", src.name(), rand_u32()))?;
            b.native_rename(&src.path, &tmp, false).await?;
            if let Err(e2) = b.native_rename(&tmp, &dst.path, false).await {
                let _ = b.native_rename(&tmp, &src.path, false).await;
                return Err(e2);
            }
            Ok(ItemEnd::done())
        }
        Err(e) => Err(e),
    }
}

fn rand_u32() -> u32 {
    use std::hash::{BuildHasher, Hasher};
    std::collections::hash_map::RandomState::new().build_hasher().finish() as u32
}

/// Job note while a roll back is under way (REN-4).
pub(crate) const ROLLING_BACK: &str = "Rolling back";

/// REN-4: a move was cut short by a crash or restart. Ask what to do.
pub(crate) async fn interrupted_move(inner: Arc<Inner>, id: JobId) {
    let Ok(s) = inner.journal.stats(id) else { return };
    inner.emit_job(id);
    let stop = CancellationToken::new();
    // A roll back that was itself cut short continues: the user already chose.
    let rolling_back =
        inner.journal.job_bare(id).ok().flatten().is_some_and(|j| j.error.as_deref() == Some(ROLLING_BACK));
    let answer = if rolling_back {
        Ok(Choice::RollBack)
    } else {
        let kind = QuestionKind::InterruptedMove { done: s.done_items, total: s.total_items };
        inner
            .ask(id, None, kind, vec![Choice::ResumeMove, Choice::RollBack, Choice::Cancel], false, &stop)
            .await
            .map(|a| a.choice)
    };
    match answer {
        Ok(Choice::ResumeMove) => {
            let _ = inner.journal.set_job_state(id, JobState::Queued, None);
            inner.emit_job(id);
            inner.wake.notify_one();
        }
        Ok(Choice::RollBack) => {
            // The note makes the choice durable. Without it, a restart in the
            // middle would offer "Resume" for a folder that is partly moved back.
            if inner.journal.set_job_state(id, JobState::Running, Some(ROLLING_BACK)).is_err() {
                return;
            }
            inner.emit_job(id);
            let note = match roll_back(&inner, id).await {
                Ok(0) => "Rolled back: everything is where it was.".to_string(),
                Ok(n) => format!("Rolled back, except {n} item(s) whose original name is now taken."),
                Err(e) => format!("Roll back stopped: {e}"),
            };
            // The job first: while items are still queued, a restart comes back here.
            if inner.journal.set_job_state(id, JobState::Cancelled, Some(&note)).is_ok() {
                let _ = inner.journal.restate_items(
                    id,
                    &[ItemState::Queued, ItemState::Paused, ItemState::Failed],
                    ItemState::Cancelled,
                    true,
                );
            }
            inner.emit_job(id);
        }
        Ok(_) => {
            // Leave things as they are.
            let _ =
                inner.journal.restate_items(id, &[ItemState::Queued, ItemState::Paused], ItemState::Cancelled, false);
            let _ = inner.journal.set_job_state(
                id,
                JobState::Cancelled,
                Some("Stopped part-way: some items are at the new location and some at the old one."),
            );
            inner.emit_job(id);
        }
        // Shut down or removed while waiting: the question is asked again next start.
        Err(_) => {}
    }
}

/// Undo an interrupted move, newest change first. Returns how many items
/// could not be restored.
async fn roll_back(inner: &Arc<Inner>, job: JobId) -> Result<u64> {
    let mut stuck = 0u64;
    let mut before = ItemId::MAX;
    loop {
        let rows = inner.journal.moved_items(job, before, 200)?;
        if rows.is_empty() {
            break;
        }
        for row in rows {
            before = row.view.id;
            match undo(inner, &row).await {
                Ok(true) => {
                    let _ = inner.journal.set_move_step(row.view.id, MoveStep::Planned);
                    inner.journal.finish_item(
                        row.view.id,
                        ItemState::Cancelled,
                        Some("rolled back"),
                        None,
                        Some(0),
                        false,
                    )?;
                }
                Ok(false) => stuck += 1,
                Err(e) => {
                    stuck += 1;
                    inner.journal.finish_item(
                        row.view.id,
                        row.view.state,
                        Some(&format!("could not be rolled back: {e}")),
                        None,
                        None,
                        true,
                    )?;
                }
            }
        }
    }
    Ok(stuck)
}

/// Returns `Ok(false)` when the original name has been taken by something else.
async fn undo(inner: &Arc<Inner>, row: &ItemRow) -> Result<bool> {
    match row.view.op {
        // A source folder we removed: put it back.
        Op::Rmdir => {
            if row.view.state == ItemState::Done
                && let Some(src) = &row.view.src
            {
                inner.backend(&src.remote).await?.mkdir(&src.path).await?;
            }
            Ok(true)
        }
        // A destination folder we created: remove it if nothing else is in it.
        Op::Mkdir => {
            if row.view.state == ItemState::Done
                && let Some(dst) = &row.view.dst
            {
                let b = inner.backend(&dst.remote).await?;
                let _ = b.delete(&[DeleteItem::dir(dst.path.clone())]).await;
            }
            Ok(true)
        }
        Op::NativeRename => {
            let (src, dst) = (need(&row.view.src, "source")?, need(&row.view.dst, "destination")?);
            let b = inner.backend(&src.remote).await?;
            if stat_opt(b.as_ref(), &dst.path).await?.is_none() {
                return Ok(true);
            }
            if stat_opt(b.as_ref(), &src.path).await?.is_some() {
                return Ok(false);
            }
            b.native_rename(&dst.path, &src.path, false).await?;
            Ok(true)
        }
        Op::MoveObject => {
            let (src, dst) = (need(&row.view.src, "source")?, need(&row.view.dst, "destination")?);
            let sb = inner.backend(&src.remote).await?;
            let db = inner.backend(&dst.remote).await?;
            let method = row.method.unwrap_or(MoveMethod::TransferDelete);
            let at_src = stat_opt(sb.as_ref(), &src.path).await?;
            let at_dst = stat_opt(db.as_ref(), &dst.path).await?;
            if let Some(resume) = &row.resume {
                crate::exec::discard_partial(&db, &dst.path, resume).await;
            }
            match (at_src, at_dst) {
                // Never got as far as copying.
                (Some(_), None) => Ok(true),
                (None, None) => Ok(true),
                // Copied but the original is still there: drop our copy.
                (Some(s), Some(d)) => {
                    // Once the copy was verified the original may have been deleted. What has
                    // its name now is then either the original, put back by an earlier
                    // attempt, or a stranger; beside a stranger our copy is the only one left.
                    if row.view.move_step.is_some_and(|st| st >= MoveStep::Verified)
                        && !row.src_entry.as_ref().is_some_and(|e| is_original(e, &s))
                    {
                        return Ok(false);
                    }
                    // Ours if the journal says the copy was made, or at least begun
                    // (a crash can fall between the copy and its journal entry).
                    let started = row.view.move_step.is_some_and(|st| st >= MoveStep::Copied) || row.resume.is_some();
                    let ours = started && d.is_file() && same_content(&s, &d).is_ok();
                    if ours {
                        db.delete(&[DeleteItem::file(dst.path.clone())]).await.into_iter().next().unwrap_or(Ok(()))?;
                    }
                    Ok(true)
                }
                // Fully moved: bring it back.
                (None, Some(d)) => {
                    put_back(&sb, &db, src, dst, &d, method).await?;
                    Ok(true)
                }
            }
        }
        _ => Ok(true),
    }
}

async fn put_back(
    sb: &DynBackend,
    db: &DynBackend,
    src: &Location,
    dst: &Location,
    at_dst: &Entry,
    method: MoveMethod,
) -> Result<()> {
    let pin = VersionPin::from_entry(at_dst);
    match method {
        MoveMethod::PerObjectMove | MoveMethod::NativeRename => db.native_rename(&dst.path, &src.path, false).await,
        MoveMethod::ServerCopyDelete => {
            let back = db.server_copy(&dst.path, &src.path, &pin).await?;
            if back.size != at_dst.size {
                return Err(Error::other("the restored copy does not match"));
            }
            db.delete(&[DeleteItem::file(dst.path.clone())]).await.into_iter().next().unwrap_or(Ok(()))
        }
        MoveMethod::TransferDelete => {
            let spec = TransferSpec {
                src: db.clone(),
                src_path: dst.path.clone(),
                dst: sb.clone(),
                dst_path: src.path.clone(),
                src_entry: Some(at_dst.clone()),
            };
            // `transfer_file` verifies the copy before returning.
            transfer_file(&spec, &TransferOptions::default(), Arc::new(NoSink)).await?;
            db.delete(&[DeleteItem::file(dst.path.clone())]).await.into_iter().next().unwrap_or(Ok(()))
        }
    }
}
