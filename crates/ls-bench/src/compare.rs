//! Comparing and planning two real local folder trees (spec §12.1 row 6).

use crate::util::*;
use ls_engine::Location;
use ls_sync::{CompareOptions, Mode, StateDb, SyncJob, compare, no_progress, plan};
use ls_vfs::DynBackend;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime};
use tokio_util::sync::CancellationToken;

pub struct CompareArgs {
    pub files: usize,
    pub dirs: usize,
    pub file_bytes: usize,
    pub runs: usize,
    /// Leave the trees in place afterwards (and reuse them when they exist).
    pub keep: bool,
    /// Only remove trees left by `keep`.
    pub delete_only: bool,
}

/// Every 1000th file is missing on the right, and the right has 100 files of its own.
const MISSING_EVERY: usize = 1000;
const EXTRA_RIGHT: usize = 100;

fn rel(i: usize, dirs: usize) -> String {
    format!("d{:04}/file-{i:07}.dat", i % dirs)
}

/// Create one side with `threads` writers. All files get the same
/// modification time, so the two sides compare as equal by time and size.
fn create_side(root: &Path, right: bool, a: &CompareArgs) -> Res<usize> {
    let mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    for d in 0..a.dirs {
        std::fs::create_dir_all(root.join(format!("d{d:04}")))?;
    }
    let total = a.files + if right { EXTRA_RIGHT } else { 0 };
    let next = AtomicUsize::new(0);
    let made = AtomicUsize::new(0);
    let body = vec![b'x'; a.file_bytes];
    let failed = std::sync::Mutex::new(None::<std::io::Error>);
    std::thread::scope(|s| {
        for _ in 0..16 {
            s.spawn(|| {
                loop {
                    let start = next.fetch_add(256, Ordering::Relaxed);
                    if start >= total || failed.lock().unwrap().is_some() {
                        break;
                    }
                    for i in start..(start + 256).min(total) {
                        if right && i < a.files && i % MISSING_EVERY == 0 {
                            continue;
                        }
                        // The right side's own files differ in size and time from everything
                        // else, so move detection cannot pair them with the missing ones.
                        let extra = i >= a.files;
                        let r = std::fs::File::create(root.join(rel(i, a.dirs))).and_then(|f| {
                            if !body.is_empty() {
                                std::io::Write::write_all(&mut &f, &body)?;
                            }
                            if extra {
                                std::io::Write::write_all(&mut &f, b"extra")?;
                            }
                            f.set_modified(if extra { mtime + Duration::from_secs(86_400) } else { mtime })
                        });
                        match r {
                            Ok(()) => {
                                made.fetch_add(1, Ordering::Relaxed);
                            }
                            Err(e) => {
                                *failed.lock().unwrap() = Some(e);
                                return;
                            }
                        }
                    }
                }
            });
        }
    });
    if let Some(e) = failed.into_inner().unwrap() {
        return Err(e.into());
    }
    Ok(made.load(Ordering::Relaxed))
}

/// The floor for any tool on this disk: list a tree and read each file's
/// size and time, one thread per tree, nothing else.
fn bare_walk(root: &Path) -> std::io::Result<usize> {
    let mut n = 0;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for e in std::fs::read_dir(&dir)? {
            let e = e?;
            let m = e.metadata()?;
            if m.is_dir() {
                stack.push(e.path());
            } else {
                let _ = (m.len(), m.modified()?);
                n += 1;
            }
        }
    }
    Ok(n)
}

pub async fn run(scratch: &Path, a: CompareArgs) -> Res<()> {
    let base = scratch.join("compare-trees");
    let (left, right): (PathBuf, PathBuf) = (base.join("left"), base.join("right"));
    if a.delete_only {
        return remove(&base);
    }
    if !(a.keep && left.exists() && right.exists()) {
        // NTFS keeps small files inside the file record; 2 KiB per file is a generous estimate.
        require_space(scratch, (a.files as u64) * 2 * (2048 + a.file_bytes as u64))?;
        let _ = fresh_dir(scratch, "compare-trees")?;
        let started = Instant::now();
        let (l, r) = (create_side(&left, false, &a)?, create_side(&right, true, &a)?);
        let secs = started.elapsed().as_secs_f64();
        emit(json!({
            "scenario": "compare",
            "step": "create trees",
            "files_left": l,
            "files_right": r,
            "folders_per_side": a.dirs,
            "seconds": round(secs, 1),
            "files_created_per_s": round((l + r) as f64 / secs, 0),
        }));
    }

    let at = |p: &Path| -> Res<Location> { Ok(Location::parse(p.to_str().ok_or("scratch path is not UTF-8")?)?) };
    let job = SyncJob::new("bench", at(&left)?, at(&right)?, Mode::TwoWay);
    let backend: DynBackend = Arc::new(ls_backends::LocalBackend::whole_machine());
    // As `lsync sync` does it: a state database on disk, empty before the first synchronization.
    let state_dir = fresh_dir(scratch, "compare-state")?;
    let state = StateDb::open(&state_dir.join("sync-state.db"))?;
    let cancel = CancellationToken::new();
    let opts = CompareOptions::default();
    let missing = a.files.div_ceil(MISSING_EVERY);

    let (mut compare_secs, mut plan_secs, mut total_secs) = (vec![], vec![], vec![]);
    // Run 0 is the first look at freshly created trees; the rest are warm.
    for i in 0..=a.runs {
        let cpu0 = self_stats().cpu_seconds;
        let started = Instant::now();
        let c =
            compare(&job, &job.pairs[0], backend.clone(), backend.clone(), Some(&state), &opts, no_progress(), &cancel)
                .await?;
        let compared = started.elapsed().as_secs_f64();
        let p = plan(&c, &job);
        let t = *p.totals();
        let actions = p.to_actions().len();
        let total = started.elapsed().as_secs_f64();
        let stats = self_stats();
        if c.equal_files as usize != a.files - missing
            || c.diffs.len() != missing + EXTRA_RIGHT
            || t.create_right as usize != missing
            || t.create_left as usize != EXTRA_RIGHT
        {
            return Err(format!(
                "unexpected comparison: {} equal, {} to create right, {} to create left",
                c.equal_files, t.create_right, t.create_left
            )
            .into());
        }
        if i > 0 {
            compare_secs.push(compared);
            plan_secs.push(total - compared);
            total_secs.push(total);
        }
        emit(json!({
            "scenario": "compare",
            "run": i,
            "cache": if i == 0 { "first run after creating the trees (not a cold cache: it cannot be emptied without administrator rights)" } else { "warm" },
            "files_per_side": a.files,
            "compare_seconds": round(compared, 3),
            "plan_seconds": round(total - compared, 3),
            "compare_plus_plan_seconds": round(total, 3),
            "files_per_s_both_sides": round((2 * a.files) as f64 / total, 0),
            "equal_files": c.equal_files,
            "differences": c.diffs.len(),
            "planned_actions": actions,
            "process_cpu_seconds": round(stats.cpu_seconds - cpu0, 2),
            "working_set_while_plan_is_held_mib": mib(stats.working_set),
            "process_peak_working_set_mib": mib(stats.peak_working_set),
        }));
    }
    emit(json!({
        "scenario": "compare",
        "files_per_side": a.files,
        "summary_warm": {
            "compare_seconds": summary(&compare_secs),
            "plan_seconds": summary(&plan_secs),
            "compare_plus_plan_seconds": summary(&total_secs),
        },
        "process_peak_working_set_mib": mib(self_stats().peak_working_set),
    }));

    let mut walk_secs = vec![];
    for _ in 0..a.runs.min(3) {
        let (l, r) = (left.clone(), right.clone());
        let started = Instant::now();
        let (hl, hr) = (std::thread::spawn(move || bare_walk(&l)), std::thread::spawn(move || bare_walk(&r)));
        let n = hl.join().map_err(|_| "walk failed")?? + hr.join().map_err(|_| "walk failed")??;
        walk_secs.push(started.elapsed().as_secs_f64());
        if n != 2 * a.files - missing + EXTRA_RIGHT {
            return Err(format!("bare walk saw {n} files").into());
        }
    }
    emit(json!({
        "scenario": "compare",
        "baseline": "bare directory walk of both trees (std::fs, one thread per tree, size and time only, warm)",
        "summary": { "seconds": summary(&walk_secs) },
    }));

    drop(state);
    std::fs::remove_dir_all(&state_dir)?;
    if !a.keep {
        remove(&base)?;
    }
    Ok(())
}

fn remove(base: &Path) -> Res<()> {
    if !base.exists() {
        return Ok(());
    }
    let started = Instant::now();
    std::fs::remove_dir_all(base)?;
    emit(
        json!({ "scenario": "compare", "step": "delete trees", "seconds": round(started.elapsed().as_secs_f64(), 1) }),
    );
    Ok(())
}
