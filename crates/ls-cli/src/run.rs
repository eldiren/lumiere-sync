//! Following jobs from the terminal: progress, questions, summary, exit code.

use crate::{CliError, Ctx, human};
use ls_engine::*;
use ls_ipc::{Command, Session};
use std::collections::BTreeSet;
use std::io::Write;
use std::time::{Duration, Instant};

fn read_line() -> Option<String> {
    let mut s = String::new();
    match std::io::stdin().read_line(&mut s) {
        Ok(0) | Err(_) => None,
        Ok(_) => Some(s.trim().to_string()),
    }
}

async fn prompt(text: &str) -> Option<String> {
    eprint!("{text} ");
    let _ = std::io::stderr().flush();
    tokio::task::spawn_blocking(read_line).await.ok().flatten()
}

fn when(ms: Option<i64>) -> String {
    ms.and_then(chrono::DateTime::from_timestamp_millis)
        .map(|t| t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "unknown date".into())
}

async fn answer_question(q: &Question) -> Answer {
    let pick = |choice| Answer { choice, apply_to_all: false };
    match &q.kind {
        QuestionKind::Conflict { src, dst, dst_location } => {
            eprintln!(
                "\n{dst_location} already exists.\n  existing: {}, {}\n  new:      {}, {}",
                human(dst.size),
                when(dst.mtime_ms),
                human(src.size),
                when(src.mtime_ms)
            );
            loop {
                let Some(a) = prompt(
                    "[o]verwrite, overwrite if [n]ewer, if size [d]iffers, [r]ename, [s]kip, [c]ancel (add ! for all, e.g. s!):",
                )
                .await
                else {
                    return pick(Choice::Cancel);
                };
                let all = a.ends_with('!');
                let choice = match a.trim_end_matches('!').to_ascii_lowercase().as_str() {
                    "o" => Choice::Overwrite,
                    "n" => Choice::OverwriteIfNewer,
                    "d" => Choice::OverwriteIfSizeDiffers,
                    "r" => Choice::Rename,
                    "s" => Choice::Skip,
                    "c" => Choice::Cancel,
                    _ => continue,
                };
                return Answer { choice, apply_to_all: all };
            }
        }
        QuestionKind::ConfirmEmulated { objects, bytes, method, transfers_data } => {
            eprintln!(
                "\nThis storage has no native folder rename, so the move is done as: {} for {objects} objects ({}).",
                method.describe(),
                human(*bytes)
            );
            if *transfers_data {
                eprintln!("All data passes through this computer.");
            }
            eprintln!("It is not atomic: until it finishes, some objects are at the old name and some at the new one.");
            let a = prompt("Continue? [y/N]").await.unwrap_or_default();
            pick(if a.eq_ignore_ascii_case("y") { Choice::Continue } else { Choice::Cancel })
        }
        QuestionKind::DeleteBlocked { path } => {
            eprintln!("\n{path} is protected by a retention lock, so it cannot be removed from its old place.");
            let a = prompt("Copy it instead of moving? [y/N]").await.unwrap_or_default();
            pick(if a.eq_ignore_ascii_case("y") { Choice::CopyInstead } else { Choice::Cancel })
        }
        QuestionKind::InterruptedMove { done, total } => {
            eprintln!("\nA move was interrupted after {done} of {total} items.");
            loop {
                let Some(a) = prompt("[r]esume it, roll it [b]ack, or [l]eave it as it is?").await else {
                    return pick(Choice::Cancel);
                };
                match a.to_ascii_lowercase().as_str() {
                    "r" => return pick(Choice::ResumeMove),
                    "b" => return pick(Choice::RollBack),
                    "l" => return pick(Choice::Cancel),
                    _ => {}
                }
            }
        }
        QuestionKind::Confirm { title, detail } => {
            eprintln!("\n{title}\n{detail}");
            let a = prompt("Continue? [y/N]").await.unwrap_or_default();
            pick(if a.eq_ignore_ascii_case("y") { Choice::Continue } else { Choice::Cancel })
        }
    }
}

fn eta(job: &JobView) -> String {
    if job.rate_bps < 1.0 || job.total_bytes <= job.done_bytes {
        return String::new();
    }
    let secs = ((job.total_bytes - job.done_bytes) as f64 / job.rate_bps) as u64;
    if secs >= 3600 {
        format!("  about {}h {:02}m left", secs / 3600, secs % 3600 / 60)
    } else {
        format!("  about {}:{:02} left", secs / 60, secs % 60)
    }
}

fn progress_line(job: &JobView) -> String {
    let pct = if job.total_bytes > 0 {
        format!("{:3.0}%", job.done_bytes as f64 * 100.0 / job.total_bytes as f64)
    } else if job.total_items > 0 {
        format!("{:3.0}%", (job.done_items + job.skipped_items) as f64 * 100.0 / job.total_items as f64)
    } else {
        "  0%".into()
    };
    match job.state {
        JobState::Scanning => "Scanning…".to_string(),
        JobState::Queued => "Waiting in the queue…".to_string(),
        _ => format!(
            "{pct}  {}/{} items  {} of {}  {}/s{}",
            job.done_items + job.skipped_items,
            job.total_items,
            human(job.done_bytes),
            human(job.total_bytes),
            human(job.rate_bps as u64),
            eta(job)
        ),
    }
}

/// How one job ended, as an exit code (CLI-2).
fn code_for(job: &JobView) -> i32 {
    match job.state {
        JobState::Done => 0,
        JobState::PartlyFailed | JobState::Cancelled | JobState::Paused | JobState::NeedsAttention => 1,
        JobState::Failed => {
            let e = job.error.as_deref().unwrap_or("");
            if e.starts_with(GUARD_PREFIX) {
                4
            } else if e.contains("cannot connect") || e.contains("Auth") {
                3
            } else {
                1
            }
        }
        _ => 1,
    }
}

async fn summarize(ctx: &Ctx, session: &Session, job: &JobView, started: Instant) {
    if ctx.json {
        println!("{}", serde_json::json!({ "summary": job }));
        return;
    }
    let secs = started.elapsed().as_secs_f64();
    match job.state {
        JobState::Done => {
            if !ctx.quiet {
                let mut line = format!("Done: {} item(s), {}", job.done_items, human(job.done_bytes));
                if job.skipped_items > 0 {
                    line.push_str(&format!(", {} skipped", job.skipped_items));
                }
                if secs > 0.5 && job.done_bytes > 0 {
                    line.push_str(&format!(" in {secs:.1}s ({}/s)", human((job.done_bytes as f64 / secs) as u64)));
                }
                eprintln!("{line}");
                // SAFE-5: say what was actually checked.
                if let Ok(items) = session.items(job.id, 0, 2000).await {
                    let mut levels: BTreeSet<&'static str> = BTreeSet::new();
                    for i in &items {
                        if let Some(v) = i.outcome.as_ref().and_then(|o| o.verified) {
                            levels.insert(v.label());
                        }
                    }
                    if !levels.is_empty() {
                        eprintln!("Checked by: {}", levels.into_iter().collect::<Vec<_>>().join(", "));
                    }
                }
            }
        }
        JobState::PartlyFailed | JobState::Failed => {
            if job.failed_items > 0 {
                eprintln!(
                    "{} of {} item(s) failed. Completed items are in place; nothing partial was left under a final name.",
                    job.failed_items, job.total_items
                );
                if let Ok(items) = session.failed_items(job.id, 20).await {
                    for i in &items {
                        eprintln!("  {}: {}", i.display_name(), i.error.as_deref().unwrap_or("failed"));
                    }
                    if job.failed_items > items.len() as u64 {
                        eprintln!("  … and {} more", job.failed_items - items.len() as u64);
                    }
                }
                eprintln!("Try again with: lsync queue retry {}", job.id);
            } else {
                eprintln!("Failed: {}", job.error.as_deref().unwrap_or("unknown error"));
            }
        }
        JobState::Cancelled => eprintln!("{}", job.error.as_deref().unwrap_or("Cancelled.")),
        JobState::Paused => eprintln!("Paused. Continue with: lsync resume {}", job.id),
        JobState::NeedsAttention => {
            eprintln!("{}", job.error.as_deref().unwrap_or("Waiting for a decision."));
            eprintln!("See: lsync queue show {}", job.id);
        }
        _ => {}
    }
}

/// Follow the given jobs until each stops; returns the worst exit code.
pub async fn follow(ctx: &Ctx, session: &Session, ids: &[JobId]) -> Result<i32, CliError> {
    let started = Instant::now();
    let mut events = session.subscribe().await?;
    let mut left: BTreeSet<JobId> = ids.iter().copied().collect();
    let mut worst = 0;
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    let show = ctx.tty_err && !ctx.json && !ctx.quiet;
    let mut asked: BTreeSet<u64> = BTreeSet::new();
    let mut interrupted = false;
    let mut answered: Option<Instant> = None;
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);
    while !left.is_empty() {
        tokio::select! {
            e = events.recv() => {
                let Some(e) = e else { return Err(CliError::new(1, "the running Lumiere Sync instance closed")) };
                let job_id = match &e {
                    Event::Job(j) => Some(j.id),
                    Event::Item(i) => Some(i.job_id),
                    Event::Progress { job_id, .. } => Some(*job_id),
                    Event::Question(q) => Some(q.job_id),
                    _ => None,
                };
                if ctx.json && job_id.is_some_and(|j| left.contains(&j)) && !matches!(e, Event::Progress { .. }) {
                    println!("{}", serde_json::to_string(&e).unwrap_or_default());
                }
            }
            _ = tick.tick() => {}
            _ = &mut ctrl_c, if !interrupted => {
                interrupted = true;
                if show { eprintln!(); }
                eprintln!("Stopping… finished files are kept and the rest can be resumed.");
                for id in &left {
                    let _ = session.call(Command::Pause { id: *id }).await;
                }
            }
        }
        // Questions for our jobs.
        for q in session.questions().await? {
            if !left.contains(&q.job_id) || !asked.insert(q.id) {
                continue;
            }
            if !ctx.tty_in {
                // CLI-3: never prompt without a terminal.
                let _ = session
                    .call(Command::Answer {
                        question: q.id,
                        answer: Answer { choice: Choice::Cancel, apply_to_all: false },
                    })
                    .await;
                eprintln!(
                    "A decision was needed but there is no terminal to ask on. Pass --yes, or a conflict option such as --skip-existing."
                );
                worst = worst.max(4);
                continue;
            }
            if show {
                eprint!("\r\x1b[K");
            }
            let a = answer_question(&q).await;
            let _ = session.call(Command::Answer { question: q.id, answer: a }).await;
            answered = Some(Instant::now());
        }
        for id in left.clone() {
            let Some(job) = session.job(id).await? else {
                left.remove(&id);
                continue;
            };
            let waiting_on_us =
                job.state == JobState::NeedsAttention && session.questions().await?.iter().any(|q| q.job_id == id);
            let stopped = job.state.is_finished()
                || job.state == JobState::Paused
                || (job.state == JobState::NeedsAttention && !waiting_on_us);
            if stopped {
                // An answer needs a moment to take effect; do not judge the state before it has.
                if job.state == JobState::NeedsAttention
                    && answered.is_some_and(|t: Instant| t.elapsed() < Duration::from_secs(2))
                {
                    continue;
                }
                if show {
                    eprint!("\r\x1b[K");
                }
                summarize(ctx, session, &job, started).await;
                worst = worst.max(if interrupted { 130 } else { code_for(&job) });
                left.remove(&id);
            } else if show && left.len() == 1 {
                eprint!("\r\x1b[K{}", progress_line(&job));
                let _ = std::io::stderr().flush();
            }
        }
    }
    Ok(worst)
}
