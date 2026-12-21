//! `lsync sync`, `lsync jobs` and importing FreeFileSync jobs.

use crate::{CliError, Ctx, human, parse_loc};
use ls_sync::{
    CompareBy, CompareOptions, Jobs, LockOptions, Mode, PlanSummary, RunOptions, ScanProgress, StateDb, SyncError,
    SyncJob, SyncReport, Totals,
};
use std::io::Write;
use tokio_util::sync::CancellationToken;

type Res<T> = Result<T, CliError>;

impl From<SyncError> for CliError {
    fn from(e: SyncError) -> Self {
        match e {
            SyncError::Storage(e) => e.into(),
            // CLI-2: a safety guard is its own exit code.
            SyncError::Guard(g) => {
                CliError::new(4, format!("{g}\nNothing was changed. Check both folders, then pass --yes to go ahead."))
            }
            SyncError::Config(m) | SyncError::Import(m) => CliError::new(2, m),
            SyncError::Cancelled => CliError::new(130, "Stopped. Finished files are kept."),
            other => CliError::new(1, other.to_string()),
        }
    }
}

#[derive(clap::Args)]
pub struct SyncArgs {
    /// A saved job name, or a source folder followed by a destination folder
    #[arg(required = true, num_args = 1..=2)]
    pub what: Vec<String>,
    /// mirror (make the destination match), update (copy new and changed files, never delete) or two-way
    #[arg(long)]
    pub mode: Option<String>,
    /// Compare by time-and-size (default), size or content
    #[arg(long)]
    pub compare: Option<String>,
    /// Show what would happen without changing anything
    #[arg(long, short = 'n')]
    pub dry_run: bool,
    /// Leave out matching files, e.g. "*.tmp" or "/cache/" (repeatable)
    #[arg(long)]
    pub exclude: Vec<String>,
    /// In content mode, download files to compare them when the storage offers no checksum
    #[arg(long)]
    pub allow_download: bool,
    /// Save these folders and options as a job with this name
    #[arg(long)]
    pub save: Option<String>,
    /// Speed limit, e.g. 20M (bytes per second)
    #[arg(long)]
    pub limit: Option<String>,
}

#[derive(clap::Subcommand)]
pub enum JobsCmd {
    /// List saved sync jobs (the default)
    List,
    /// Show one job
    Show { name: String },
    /// Delete a saved job (the folders are not touched)
    Remove { name: String },
}

fn parse_mode(s: &str) -> Res<Mode> {
    Ok(match s.to_ascii_lowercase().as_str() {
        "mirror" => Mode::Mirror,
        "update" => Mode::Update,
        "two-way" | "twoway" | "2way" => Mode::TwoWay,
        other => return Err(CliError::new(2, format!("--mode {other}: use mirror, update or two-way"))),
    })
}

fn parse_compare(s: &str) -> Res<CompareBy> {
    Ok(match s.to_ascii_lowercase().as_str() {
        "time-and-size" | "time" => CompareBy::TimeAndSize,
        "size" => CompareBy::Size,
        "content" => CompareBy::Content,
        other => return Err(CliError::new(2, format!("--compare {other}: use time-and-size, size or content"))),
    })
}

fn mode_word(m: &Mode) -> &'static str {
    match m {
        Mode::TwoWay => "two-way",
        Mode::Mirror => "mirror",
        Mode::Update => "update",
        Mode::Custom(_) => "custom",
    }
}

fn load_jobs(ctx: &Ctx) -> Res<Jobs> {
    let p = ctx.paths.jobs_file();
    if p.exists() { Ok(Jobs::load(&p)?) } else { Ok(Jobs::parse("")?) }
}

/// `nas:` alone would be the top of a whole server, which is hardly what was meant,
/// and a mirror onto it would try to clear the server. `nas:/` says it on purpose.
fn no_bare_server(ctx: &Ctx, typed: &str) -> Res<()> {
    let Some(name) = typed.strip_suffix(':') else { return Ok(()) };
    let remotes = ls_config::Remotes::load(&ctx.paths).map_err(|e| CliError::new(2, e.to_string()))?;
    if remotes.get(name).is_some_and(|r| r.kind.has_start_folder()) {
        return Err(CliError::new(
            2,
            format!(
                "{name}: does not say which folder. Give it from the top of the server, for example {name}:/home/me/footage"
            ),
        ));
    }
    Ok(())
}

fn job_from(ctx: &Ctx, a: &SyncArgs) -> Res<SyncJob> {
    let mut job = match a.what.as_slice() {
        [name] => {
            let jobs = load_jobs(ctx)?;
            jobs.find(name).cloned().ok_or_else(|| {
                CliError::new(
                    2,
                    format!(
                        "there is no saved sync job named {name:?} (see: lsync jobs). To sync two folders, give both."
                    ),
                )
            })?
        }
        [src, dst] => {
            // A one-off run must say what it is allowed to do; there is no silent default.
            let mode = a.mode.as_deref().ok_or_else(|| {
                CliError::new(2, "choose --mode: mirror (destination becomes a copy; extra files there are deleted), update (never deletes) or two-way")
            })?;
            for typed in [src, dst] {
                no_bare_server(ctx, typed)?;
            }
            SyncJob::new(
                a.save.clone().unwrap_or_else(|| "one-off".into()),
                parse_loc(src)?,
                parse_loc(dst)?,
                parse_mode(mode)?,
            )
        }
        _ => return Err(CliError::new(2, "give a saved job name, or a source and a destination")),
    };
    if a.what.len() == 1
        && let Some(m) = &a.mode
    {
        job.mode = parse_mode(m)?;
    }
    if let Some(c) = &a.compare {
        job.compare = parse_compare(c)?;
    }
    job.filters.exclude.extend(a.exclude.iter().cloned());
    job.validate()?;
    Ok(job)
}

fn changes(t: &Totals, left: &str, right: &str) -> Vec<String> {
    let mut out = vec![];
    let mut line = |n: u64, what: &str, at: &str| {
        if n > 0 {
            out.push(format!("  {n:>8}  {what} {at}"));
        }
    };
    line(t.create_right, "new file(s) to", right);
    line(t.update_right, "changed file(s) to", right);
    line(t.delete_right, "file(s) deleted from", right);
    line(t.move_right, "file(s) renamed or moved on", right);
    line(t.create_left, "new file(s) to", left);
    line(t.update_left, "changed file(s) to", left);
    line(t.delete_left, "file(s) deleted from", left);
    line(t.move_left, "file(s) renamed or moved on", left);
    line(t.keep_both, "file(s) changed on both sides: both versions kept", "");
    line(t.unresolved_conflicts, "conflict(s) left alone: changed on both sides", "");
    line(t.blocked, "item(s) left alone because they cannot be handled safely", "");
    out
}

fn print_summary(s: &PlanSummary) {
    let (l, r) = (s.pair.left.to_string(), s.pair.right.to_string());
    println!("{l}  <->  {r}");
    let lines = changes(&s.totals, &l, &r);
    if lines.is_empty() {
        println!("  Already in sync ({} file(s) equal).", s.equal_files);
    } else {
        for line in lines {
            println!("{line}");
        }
        println!("  {} to transfer; {} file(s) already equal.", human(s.totals.bytes_to_transfer()), s.equal_files);
    }
    for w in &s.warnings {
        println!("  Note: {w}");
    }
    if let Some(g) = &s.guard {
        println!("  A real run would stop here: {g}");
    }
}

fn print_report(r: &SyncReport, quiet: bool) {
    if !quiet {
        let t = &r.planned;
        if t.operations() == 0 && r.failed.is_empty() && r.unreadable == 0 {
            println!("{} <-> {}: already in sync.", r.pair.left, r.pair.right);
        } else {
            println!(
                "{} <-> {}: {} change(s) made, {} failed, {} skipped.",
                r.pair.left,
                r.pair.right,
                r.completed,
                r.failed.len(),
                r.skipped.len()
            );
        }
        if r.unresolved_conflicts > 0 {
            println!("  {} conflict(s) were left alone: changed on both sides.", r.unresolved_conflicts);
        }
        if r.blocked > 0 {
            println!("  {} item(s) were left alone because they cannot be handled safely.", r.blocked);
        }
        if r.versions_pruned > 0 {
            println!("  {} old version(s) removed by the retention rule.", r.versions_pruned);
        }
        for w in &r.warnings {
            println!("  Note: {w}");
        }
        for s in r.skipped.iter().take(20) {
            println!("  skipped {}: {}", s.path, s.message);
        }
    }
    for f in r.failed.iter().take(20) {
        eprintln!("  failed {}: {}", f.path, f.message);
    }
    if r.failed.len() > 20 {
        eprintln!("  … and {} more", r.failed.len() - 20);
    }
}

pub async fn cmd_sync(ctx: &Ctx, a: SyncArgs) -> Res<i32> {
    let job = job_from(ctx, &a)?;
    let limit_bps = match &a.limit {
        Some(l) => ls_config::parse_size(l)
            .ok_or_else(|| CliError::new(2, format!("--limit {l}: use a number such as 500k or 20M")))?,
        None => 0,
    };
    if let (Some(name), 2) = (&a.save, a.what.len()) {
        let mut jobs = load_jobs(ctx)?;
        let mut saved = job.clone();
        saved.name = name.clone();
        jobs.upsert(saved);
        jobs.save(&ctx.paths.jobs_file())?;
        if !ctx.quiet {
            eprintln!("Saved as job {name:?}. Run it again with: lsync sync {name}");
        }
    }
    let session = ctx.session().await?;
    let result = run_sync(ctx, &session, &job, &a, limit_bps).await;
    session.close(matches!(&result, Err(e) if e.code == 130)).await;
    result
}

async fn run_sync(ctx: &Ctx, session: &ls_ipc::Session, job: &SyncJob, a: &SyncArgs, limit_bps: u64) -> Res<i32> {
    let Some(engine) = session.engine() else {
        return Err(CliError::new(
            1,
            "The Lumiere Sync app is open and owns the queue. Run this sync from the app, or close the app first.",
        ));
    };
    std::fs::create_dir_all(&ctx.paths.state_dir)
        .map_err(|e| CliError::new(1, format!("cannot create the state folder: {e}")))?;
    let state = StateDb::open(&ctx.paths.state_dir.join("sync-state.db"))?;
    let compare = CompareOptions { allow_download: a.allow_download, ..Default::default() };
    let show = ctx.tty_err && !ctx.json && !ctx.quiet;
    let progress = move |p: &ScanProgress| {
        if show {
            eprint!("\r\x1b[KComparing… {} and {} item(s) read", p.left_entries, p.right_entries);
            let _ = std::io::stderr().flush();
        }
    };
    let cancel = CancellationToken::new();
    let on_ctrl_c = cancel.clone();
    let watcher = tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            on_ctrl_c.cancel();
        }
    });
    let clear = || {
        if show {
            eprint!("\r\x1b[K");
        }
    };
    let out = async {
        if a.dry_run {
            let summaries = ls_sync::dry_run(engine, job, Some(&state), &compare, &progress, &cancel).await?;
            clear();
            for s in &summaries {
                if ctx.json {
                    println!("{}", serde_json::json!({ "dry_run": s }));
                } else {
                    print_summary(s);
                }
            }
            if !ctx.json && !ctx.quiet {
                println!("Nothing was changed (dry run).");
            }
            return Ok(0);
        }
        let run = RunOptions {
            lock: LockOptions { state_dir: Some(ctx.paths.state_dir.clone()), ..Default::default() },
            // CLI-3: only an explicit --yes overrides a safety guard.
            override_guard: ctx.yes,
            limit_bps,
            ..Default::default()
        };
        let reports = ls_sync::sync_job(engine, job, Some(&state), &compare, &run, &progress, &cancel).await?;
        clear();
        let mut code = 0;
        for r in &reports {
            if ctx.json {
                println!("{}", serde_json::json!({ "report": r }));
            } else {
                print_report(r, ctx.quiet);
            }
            if !r.failed.is_empty() || !r.is_complete() {
                code = 1;
            }
        }
        Ok(code)
    }
    .await;
    watcher.abort();
    if out.is_err() {
        clear();
    }
    out
}

pub fn cmd_jobs(ctx: &Ctx, cmd: Option<JobsCmd>) -> Res<i32> {
    let mut jobs = load_jobs(ctx)?;
    match cmd.unwrap_or(JobsCmd::List) {
        JobsCmd::List => {
            if ctx.json {
                for j in &jobs.jobs {
                    println!("{}", serde_json::to_string(j).unwrap_or_default());
                }
            } else if jobs.jobs.is_empty() {
                println!(
                    "No saved sync jobs. Create one with: lsync sync <source> <destination> --mode mirror --save <name>"
                );
            } else {
                for j in &jobs.jobs {
                    let first = j.pairs.first().map(|p| format!("{}  <->  {}", p.left, p.right)).unwrap_or_default();
                    let more =
                        if j.pairs.len() > 1 { format!("  (+{} more)", j.pairs.len() - 1) } else { String::new() };
                    println!("{:<20} {:<8} {first}{more}", j.name, mode_word(&j.mode));
                }
            }
        }
        JobsCmd::Show { name } => {
            let j = jobs
                .find(&name)
                .ok_or_else(|| CliError::new(1, format!("there is no saved sync job named {name:?}")))?;
            if ctx.json {
                println!("{}", serde_json::to_string(j).unwrap_or_default());
            } else {
                let mut one = Jobs::parse("")?;
                one.upsert(j.clone());
                print!("{}", one.to_toml()?);
            }
        }
        JobsCmd::Remove { name } => {
            if !jobs.remove(&name) {
                return Err(CliError::new(1, format!("there is no saved sync job named {name:?}")));
            }
            jobs.save(&ctx.paths.jobs_file())?;
            if !ctx.quiet {
                println!("Removed job {name}. The folders were not touched.");
            }
        }
    }
    Ok(0)
}

/// `lsync import ffs <file>`: FreeFileSync `.ffs_gui` / `.ffs_batch`.
pub fn import_ffs(ctx: &Ctx, path: Option<String>) -> Res<i32> {
    let path = path.ok_or_else(|| CliError::new(2, "give the FreeFileSync file to import (.ffs_gui or .ffs_batch)"))?;
    let got = ls_sync::import_ffs_file(std::path::Path::new(&path))?;
    let mut jobs = load_jobs(ctx)?;
    for j in &got.jobs {
        jobs.upsert(j.clone());
    }
    jobs.save(&ctx.paths.jobs_file())?;
    if ctx.json {
        println!(
            "{}",
            serde_json::json!({
                "imported": got.jobs.iter().map(|j| j.name.clone()).collect::<Vec<_>>(),
                "notes": got.notes,
                "remotes_needed": got.remotes_needed.iter().map(|r| r.name.clone()).collect::<Vec<_>>(),
            })
        );
        return Ok(0);
    }
    println!("Imported {} sync job(s) from {path}. The original file was not changed.", got.jobs.len());
    for j in &got.jobs {
        println!("  {:<20} {}", j.name, mode_word(&j.mode));
    }
    if !got.remotes_needed.is_empty() {
        println!("These jobs use servers that are not set up yet. Add each one, then the job can run:");
        for r in &got.remotes_needed {
            let kind = if r.scheme == "sftp" { "sftp" } else { "ftp" };
            let mut cmd = format!("lsync remote add {} {kind} --host {}", r.name, r.host);
            if let Some(p) = r.port {
                cmd.push_str(&format!(" --port {p}"));
            }
            if let Some(u) = &r.user {
                cmd.push_str(&format!(" --user {u}"));
            }
            println!("  {cmd}");
            if r.had_saved_password {
                println!("    (its saved password is not imported; you will be asked for it)");
            }
        }
    }
    if !got.notes.is_empty() {
        println!("Needs attention:");
        for n in &got.notes {
            println!("  - {n}");
        }
    }
    Ok(0)
}
