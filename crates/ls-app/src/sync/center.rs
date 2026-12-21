//! Saved sync jobs, what is known about their runs, and the runs that start by themselves (SYNC-13).

use super::model::{ChangeWatch, attention_after, copy_name, is_due, watchable};
use crate::bridge::Core;
use crate::files::model::display_path;
use gpui_kit::{App, AppContext as _, Context, Entity, EventEmitter, Global, Task};
use ls_config::Paths;
use ls_sync::{
    CompareOptions, FfsImport, Jobs, LOCK_FILE_NAME, LockOptions, RunOptions, STATE_FILE_NAME, StateDb, SyncError,
    SyncJob, SyncReport, no_progress,
};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tokio_util::sync::CancellationToken;

/// How often saved jobs are checked for a run that is due.
const TICK: Duration = Duration::from_secs(5);

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// The local time zone's current offset from UTC, in seconds.
pub fn utc_offset_secs() -> i32 {
    chrono::Local::now().offset().local_minus_utc()
}

pub fn run_options(paths: &Paths, override_guard: bool) -> RunOptions {
    RunOptions {
        lock: LockOptions { state_dir: Some(paths.state_dir.clone()), ..Default::default() },
        override_guard,
        ..Default::default()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncEvent {
    /// Something the person should see wherever they are in the app.
    Attention(String),
}

/// Watches the local folders of jobs that run on folder changes.
struct FolderWatcher {
    /// What is watched, to notice when the jobs changed.
    key: Vec<(PathBuf, String)>,
    _watcher: Option<notify::RecommendedWatcher>,
    changes: std::sync::mpsc::Receiver<String>,
}

impl FolderWatcher {
    fn new(key: Vec<(PathBuf, String)>) -> Self {
        use notify::Watcher as _;
        let (tx, changes) = std::sync::mpsc::channel();
        let roots = key.clone();
        let handler = move |event: notify::Result<notify::Event>| {
            let Ok(event) = event else { return };
            if matches!(event.kind, notify::EventKind::Access(_)) {
                return;
            }
            for path in &event.paths {
                // Our own lock and state files say nothing about the person's files.
                let own = path.file_name().is_some_and(|n| n == LOCK_FILE_NAME || n == STATE_FILE_NAME);
                if own {
                    continue;
                }
                for (root, job) in &roots {
                    if path.starts_with(root) {
                        let _ = tx.send(job.clone());
                    }
                }
            }
        };
        let mut watcher = notify::recommended_watcher(handler).ok();
        if let Some(w) = &mut watcher {
            for (root, _) in &key {
                // A folder that is missing right now is simply not watched until the jobs are read again.
                let _ = w.watch(root, notify::RecursiveMode::Recursive);
            }
        }
        Self { key, _watcher: watcher, changes }
    }
}

pub struct SyncCenter {
    pub jobs: Jobs,
    /// Why the jobs file could not be read, when it could not.
    pub load_error: Option<String>,
    state: Option<Arc<StateDb>>,
    /// When every pair of a job last finished completely, from the state database.
    last_run: HashMap<String, Option<i64>>,
    /// When a job was last started by itself in this session, finished or not.
    attempts: HashMap<String, i64>,
    running: HashSet<String>,
    /// The job whose preview is open; it is not started by itself meanwhile.
    preview: Option<String>,
    attention: HashMap<String, String>,
    changes: HashMap<String, ChangeWatch>,
    watcher: Option<FolderWatcher>,
    prev_tick_ms: i64,
    jobs_mtime: Option<SystemTime>,
    /// Runs started by the schedule or by folder changes since the app started.
    pub automatic_runs: u64,
    _tick: Task<()>,
}

impl EventEmitter<SyncEvent> for SyncCenter {}

#[derive(Clone)]
pub struct SharedSync(pub Entity<SyncCenter>);

impl Global for SharedSync {}

impl SharedSync {
    pub fn get(cx: &App) -> Entity<SyncCenter> {
        cx.global::<SharedSync>().0.clone()
    }
}

fn read_jobs(paths: &Paths) -> (Jobs, Option<String>, Option<SystemTime>) {
    let file = paths.jobs_file();
    let mtime = std::fs::metadata(&file).and_then(|m| m.modified()).ok();
    let empty = || Jobs::parse("").unwrap_or(Jobs { version: ls_sync::JOBS_VERSION, jobs: vec![] });
    if !file.exists() {
        return (empty(), None, mtime);
    }
    match Jobs::load(&file) {
        Ok(jobs) => (jobs, None, mtime),
        Err(e) => (empty(), Some(e.to_string()), mtime),
    }
}

impl SyncCenter {
    pub fn install(cx: &mut App) -> Entity<SyncCenter> {
        let center = cx.new(SyncCenter::new);
        cx.set_global(SharedSync(center.clone()));
        center
    }

    fn new(cx: &mut Context<Self>) -> Self {
        let paths = Core::get(cx).paths.clone();
        let (jobs, load_error, jobs_mtime) = read_jobs(&paths);
        let tick = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(TICK).await;
                if this.update(cx, |this, cx| this.tick(now_ms(), cx)).is_err() {
                    break;
                }
            }
        });
        let mut this = Self {
            jobs,
            load_error,
            // Opened lazily again by `state_db` if this fails, which then says why.
            state: StateDb::open(&paths.state_dir.join("sync-state.db")).ok().map(Arc::new),
            last_run: HashMap::new(),
            attempts: HashMap::new(),
            running: HashSet::new(),
            preview: None,
            attention: HashMap::new(),
            changes: HashMap::new(),
            watcher: None,
            prev_tick_ms: now_ms(),
            jobs_mtime,
            automatic_runs: 0,
            _tick: tick,
        };
        this.refresh();
        this
    }

    /// The database that remembers what was synchronized (SYNC-4).
    pub fn state_db(&mut self, cx: &App) -> Result<Arc<StateDb>, String> {
        if let Some(db) = &self.state {
            return Ok(db.clone());
        }
        let dir = Core::get(cx).paths.state_dir.clone();
        let db = Arc::new(StateDb::open(&dir.join("sync-state.db")).map_err(|e| e.to_string())?);
        self.state = Some(db.clone());
        Ok(db)
    }

    /// Bring what is derived from the jobs up to date: last runs and watched folders.
    fn refresh(&mut self) {
        let names: HashSet<&str> = self.jobs.jobs.iter().map(|j| j.name.as_str()).collect();
        self.attention.retain(|name, _| names.contains(name.as_str()));
        self.attempts.retain(|name, _| names.contains(name.as_str()));
        self.changes.retain(|name, _| names.contains(name.as_str()));
        self.last_run.clear();
        if let Some(db) = &self.state {
            for job in &self.jobs.jobs {
                let times: Vec<Option<i64>> = job.pairs.iter().map(|p| db.last_sync_ms(p).ok().flatten()).collect();
                let all = times.iter().copied().collect::<Option<Vec<i64>>>().and_then(|t| t.into_iter().min());
                self.last_run.insert(job.name.clone(), all);
            }
        }
        let mut key: Vec<(PathBuf, String)> = vec![];
        for job in &self.jobs.jobs {
            if job.automation.settle_secs().is_none() || !watchable(job) {
                continue;
            }
            for side in job.pairs.iter().flat_map(|p| [&p.left, &p.right]) {
                if side.is_local() && !side.path.is_root() {
                    key.push((PathBuf::from(display_path(side)), job.name.clone()));
                }
            }
        }
        if key.is_empty() {
            self.watcher = None;
        } else if self.watcher.as_ref().is_none_or(|w| w.key != key) {
            self.watcher = Some(FolderWatcher::new(key));
        }
    }

    pub fn reload(&mut self, cx: &mut Context<Self>) {
        let paths = Core::get(cx).paths.clone();
        (self.jobs, self.load_error, self.jobs_mtime) = read_jobs(&paths);
        self.refresh();
        cx.notify();
    }

    fn store(&mut self, cx: &mut Context<Self>) -> Result<(), String> {
        let paths = Core::get(cx).paths.clone();
        let file = paths.jobs_file();
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        let saved = self.jobs.save(&file).map_err(|e| e.to_string());
        if saved.is_err() {
            // Show what is really on disk again.
            self.reload(cx);
            return saved;
        }
        self.jobs_mtime = std::fs::metadata(&file).and_then(|m| m.modified()).ok();
        self.load_error = None;
        self.refresh();
        cx.notify();
        Ok(())
    }

    /// Save a new job, or the edited version of the job that was called `old_name`.
    pub fn save_job(&mut self, old_name: Option<&str>, job: SyncJob, cx: &mut Context<Self>) -> Result<(), String> {
        job.validate().map_err(|e| e.to_string())?;
        if old_name != Some(job.name.as_str()) && self.jobs.find(&job.name).is_some() {
            return Err(format!("There is already a job named “{}”. Choose another name.", job.name));
        }
        if let Some(old) = old_name
            && old != job.name
        {
            if self.running.contains(old) {
                return Err("This job is running right now. Rename it when it has finished.".into());
            }
            self.jobs.remove(old);
            if let Some(text) = self.attention.remove(old) {
                self.attention.insert(job.name.clone(), text);
            }
        }
        self.jobs.upsert(job);
        self.store(cx)
    }

    /// Remove the saved job. The folders are not touched.
    pub fn delete_job(&mut self, name: &str, cx: &mut Context<Self>) -> Result<(), String> {
        if self.running.contains(name) {
            return Err("This job is running right now. Delete it when it has finished.".into());
        }
        self.jobs.remove(name);
        self.store(cx)
    }

    /// Returns the name of the copy. A copy never runs by itself until it is switched on.
    pub fn duplicate(&mut self, name: &str, cx: &mut Context<Self>) -> Result<String, String> {
        let Some(mut copy) = self.jobs.find(name).cloned() else {
            return Err(format!("There is no job named “{name}” any more."));
        };
        copy.name = copy_name(name, |n| self.jobs.find(n).is_some());
        copy.automation.enabled = false;
        let new_name = copy.name.clone();
        self.jobs.upsert(copy);
        self.store(cx).map(|_| new_name)
    }

    /// Import a FreeFileSync file. Imported jobs replace saved jobs of the same name.
    pub fn import_ffs(&mut self, path: &std::path::Path, cx: &mut Context<Self>) -> Result<FfsImport, String> {
        let got = ls_sync::import_ffs_file(path).map_err(|e| e.to_string())?;
        for job in &got.jobs {
            self.jobs.upsert(job.clone());
        }
        self.store(cx)?;
        Ok(got)
    }

    pub fn last_run(&self, name: &str) -> Option<i64> {
        self.last_run.get(name).copied().flatten()
    }

    /// The last run as the schedule sees it: finished completely, or tried in this session.
    pub fn last_for_schedule(&self, name: &str) -> Option<i64> {
        self.last_run(name).max(self.attempts.get(name).copied())
    }

    pub fn is_running(&self, name: &str) -> bool {
        self.running.contains(name)
    }

    pub fn attention(&self, name: &str) -> Option<&str> {
        self.attention.get(name).map(String::as_str)
    }

    pub fn attention_count(&self) -> usize {
        self.attention.len()
    }

    pub fn dismiss_attention(&mut self, name: &str, cx: &mut Context<Self>) {
        if self.attention.remove(name).is_some() {
            cx.notify();
        }
    }

    pub fn set_preview(&mut self, name: Option<String>, cx: &mut Context<Self>) {
        self.preview = name;
        cx.notify();
    }

    /// Claim a job for a run started by the person. False: it is already running.
    pub fn begin_run(&mut self, name: &str, cx: &mut Context<Self>) -> bool {
        let free = self.running.insert(name.to_string());
        if free {
            self.changes.entry(name.to_string()).or_default().started();
            cx.notify();
        }
        free
    }

    /// The file lists that show something inside the folders of this job read them again.
    fn folders_changed(&self, name: &str, cx: &mut Context<Self>) {
        let roots: Vec<ls_engine::Location> = self
            .jobs
            .jobs
            .iter()
            .filter(|j| j.name == name)
            .flat_map(|j| j.pairs.iter().flat_map(|p| [p.left.clone(), p.right.clone()]))
            .collect();
        if !roots.is_empty() && cx.has_global::<crate::queue::SharedQueue>() {
            let queue = crate::queue::SharedQueue::get(cx);
            queue.update(cx, |_, cx| cx.emit(crate::queue::QueueEvent::TreesChanged(roots)));
        }
    }

    pub fn end_run(&mut self, name: &str, cx: &mut Context<Self>) {
        self.folders_changed(name, cx);
        self.running.remove(name);
        self.changes.entry(name.to_string()).or_default().finished(now_ms());
        // What the person just did replaces what an earlier automatic run complained about.
        self.attention.remove(name);
        self.refresh();
        cx.notify();
    }

    fn busy(&self, name: &str) -> bool {
        self.running.contains(name) || self.preview.as_deref() == Some(name)
    }

    /// Start every saved job whose time has come. Called on a timer; tests call it directly.
    pub fn tick(&mut self, now_ms: i64, cx: &mut Context<Self>) {
        let paths = Core::get(cx).paths.clone();
        let on_disk = std::fs::metadata(paths.jobs_file()).and_then(|m| m.modified()).ok();
        if on_disk != self.jobs_mtime {
            // `lsync` or an editor changed the jobs.
            self.reload(cx);
        }
        if let Some(w) = &self.watcher {
            for name in w.changes.try_iter() {
                let running = self.running.contains(&name);
                self.changes.entry(name).or_default().changed(now_ms, running);
            }
        }
        let prev = std::mem::replace(&mut self.prev_tick_ms, now_ms);
        let offset = utc_offset_secs();
        let due: Vec<SyncJob> = self
            .jobs
            .jobs
            .iter()
            .filter(|job| {
                let busy = self.busy(&job.name);
                let timed = is_due(job, prev, now_ms, self.last_for_schedule(&job.name), offset, busy);
                let changed = !busy
                    && job
                        .automation
                        .settle_secs()
                        .is_some_and(|s| self.changes.get(&job.name).is_some_and(|w| w.is_due(now_ms, s)));
                timed || changed
            })
            .cloned()
            .collect();
        for job in due {
            self.start_automatic(job, now_ms, cx);
        }
        // "Next run" texts depend on the clock.
        cx.notify();
    }

    fn start_automatic(&mut self, job: SyncJob, now_ms: i64, cx: &mut Context<Self>) {
        let name = job.name.clone();
        self.attempts.insert(name.clone(), now_ms);
        self.changes.entry(name.clone()).or_default().started();
        let state = match self.state_db(cx) {
            Ok(state) => state,
            Err(e) => {
                self.needs_attention(&name, format!("The automatic run could not start: {e}"), cx);
                return;
            }
        };
        self.running.insert(name.clone());
        self.automatic_runs += 1;
        let core = Core::get(cx).clone();
        let engine = core.engine.clone();
        // SYNC-8: a run nobody watches never overrides a safety guard.
        let options = run_options(&core.paths, false);
        let work = core.spawn_pinned(move || async move {
            let cancel = CancellationToken::new();
            ls_sync::sync_job(&engine, &job, Some(&state), &CompareOptions::default(), &options, no_progress(), &cancel)
                .await
        });
        cx.spawn(async move |this, cx| {
            let result =
                work.await.unwrap_or_else(|e| Err(SyncError::Config(format!("the run stopped unexpectedly ({e})"))));
            let _ = this.update(cx, |this, cx| this.automatic_finished(&name, result, cx));
        })
        .detach();
    }

    fn needs_attention(&mut self, name: &str, text: String, cx: &mut Context<Self>) {
        cx.emit(SyncEvent::Attention(format!("Sync job “{name}”: {text}")));
        self.attention.insert(name.to_string(), text);
        cx.notify();
    }

    fn automatic_finished(&mut self, name: &str, result: Result<Vec<SyncReport>, SyncError>, cx: &mut Context<Self>) {
        let now = now_ms();
        self.folders_changed(name, cx);
        self.running.remove(name);
        self.attempts.insert(name.to_string(), now);
        self.changes.entry(name.to_string()).or_default().finished(now);
        self.refresh();
        match attention_after(&result) {
            Some(text) => self.needs_attention(name, text, cx),
            None => {
                self.attention.remove(name);
            }
        }
        cx.notify();
    }
}
