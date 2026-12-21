use crate::journal::{Journal, Stats, apply_stats};
use crate::model::*;
use async_trait::async_trait;
use ls_backends::{HttpBackend, LocalBackend};
use ls_vfs::{DynBackend, Error, ErrorKind, Result};
use ls_xfer::MemoryBudget;
use ls_xfer::limit::Bucket;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::sync::{Notify, Semaphore, broadcast, oneshot};
use tokio_util::sync::CancellationToken;

/// Job errors that start with this were stopped by a safety check (CLI exit code 4).
pub const GUARD_PREFIX: &str = "Stopped by a safety check: ";

/// Turns a remote name into a connected backend. The empty name is this computer.
#[async_trait]
pub trait Resolver: Send + Sync + 'static {
    async fn backend(&self, remote: &str) -> Result<DynBackend>;
}

/// A fixed set of backends (tests, and callers that connect up front).
#[derive(Default)]
pub struct MapResolver {
    map: Mutex<HashMap<String, DynBackend>>,
}

impl MapResolver {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn with(self, name: &str, b: DynBackend) -> Self {
        self.insert(name, b);
        self
    }
    pub fn insert(&self, name: &str, b: DynBackend) {
        self.map.lock().unwrap().insert(name.to_string(), b);
    }
}

#[async_trait]
impl Resolver for MapResolver {
    async fn backend(&self, remote: &str) -> Result<DynBackend> {
        if let Some(b) = self.map.lock().unwrap().get(remote) {
            return Ok(b.clone());
        }
        if remote.is_empty() {
            return Ok(Arc::new(LocalBackend::whole_machine()));
        }
        Err(Error::new(ErrorKind::NotFound, format!("there is no remote named {remote:?}")))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct EngineSettings {
    pub max_active_jobs: usize,
    /// XFER-22.
    pub parallel_large_files: usize,
    pub parallel_small_files: usize,
    pub segment_threshold: u64,
    /// Smallest piece worth its own connection.
    pub min_split: u64,
    pub initial_connections: usize,
    pub max_connections: usize,
    pub retries: u32,
    pub retry_base_delay: Duration,
    pub memory_bytes: u64,
    /// XFER-21; 0 = unlimited.
    pub limit_down_bps: u64,
    pub limit_up_bps: u64,
    /// REN-10.
    pub confirm_emulated_over: u64,
    /// XFER-20: connections allowed per remote (missing = backend default).
    pub endpoint_connections: HashMap<String, usize>,
}

impl Default for EngineSettings {
    fn default() -> Self {
        Self {
            max_active_jobs: 3,
            parallel_large_files: 2,
            parallel_small_files: 8,
            segment_threshold: 16 << 20,
            min_split: 1 << 20,
            initial_connections: 4,
            max_connections: 16,
            retries: 5,
            retry_base_delay: Duration::from_millis(500),
            memory_bytes: 512 << 20,
            limit_down_bps: 0,
            limit_up_bps: 0,
            confirm_emulated_over: 1000,
            endpoint_connections: HashMap::new(),
        }
    }
}

pub(crate) const RUN: u8 = 0;
pub(crate) const PAUSE: u8 = 1;
pub(crate) const CANCEL: u8 = 2;
pub(crate) const SHUTDOWN: u8 = 3;

#[derive(Clone)]
pub(crate) struct ItemCtl {
    pub token: CancellationToken,
    /// Remove the partial file when stopped.
    pub discard: Arc<AtomicBool>,
    /// Stopped by an item-level pause.
    pub pause: Arc<AtomicBool>,
}

/// Control block of a job that is being run.
pub(crate) struct JobCtl {
    pub id: JobId,
    pub stop: CancellationToken,
    pub intent: AtomicU8,
    /// A resume arrived while the pause was still taking effect.
    pub requeue: AtomicBool,
    pub options: JobOptions,
    pub policy: Mutex<ConflictPolicy>,
    pub stats: Mutex<Stats>,
    pub stats_live: AtomicBool,
    /// Bytes and rate of items in flight.
    pub live: Mutex<HashMap<ItemId, (u64, f64)>>,
    pub bucket: Arc<Bucket>,
    pub items: Mutex<HashMap<ItemId, ItemCtl>>,
    pub http: tokio::sync::Mutex<Option<HttpBackend>>,
    pub ask_lock: tokio::sync::Mutex<()>,
    pub dirty: AtomicBool,
}

impl JobCtl {
    fn new(job: &JobView) -> Self {
        Self {
            id: job.id,
            stop: CancellationToken::new(),
            intent: AtomicU8::new(RUN),
            requeue: AtomicBool::new(false),
            options: job.spec.options.clone(),
            policy: Mutex::new(job.spec.options.conflict),
            stats: Mutex::new(Stats::default()),
            stats_live: AtomicBool::new(false),
            live: Mutex::new(HashMap::new()),
            bucket: Bucket::new(job.spec.options.limit_bps),
            items: Mutex::new(HashMap::new()),
            http: tokio::sync::Mutex::new(None),
            ask_lock: tokio::sync::Mutex::new(()),
            dirty: AtomicBool::new(false),
        }
    }

    /// Stop everything and remove partial files.
    pub fn cancel_all(&self) {
        self.intent.store(CANCEL, Ordering::SeqCst);
        for c in self.items.lock().unwrap().values() {
            c.discard.store(true, Ordering::SeqCst);
        }
        self.stop.cancel();
    }
}

pub(crate) struct Inner {
    pub journal: Journal,
    pub resolver: Arc<dyn Resolver>,
    pub events: broadcast::Sender<Event>,
    pub settings: RwLock<EngineSettings>,
    pub active: Mutex<HashMap<JobId, Arc<JobCtl>>>,
    pub questions: Mutex<HashMap<u64, (Question, oneshot::Sender<Answer>)>>,
    next_question: AtomicU64,
    pub wake: Notify,
    pub large: Arc<Semaphore>,
    pub small: Arc<Semaphore>,
    lanes: Mutex<(usize, usize)>,
    pub down: Arc<Bucket>,
    pub up: Arc<Bucket>,
    pub memory: MemoryBudget,
    backends: tokio::sync::Mutex<HashMap<String, DynBackend>>,
    pub endpoint_sems: Mutex<HashMap<String, Arc<Semaphore>>>,
    pub shutdown: CancellationToken,
}

impl Inner {
    pub fn emit(&self, e: Event) {
        let _ = self.events.send(e);
    }

    pub fn job_view(&self, id: JobId) -> Result<Option<JobView>> {
        let ctl = self.active.lock().unwrap().get(&id).cloned();
        match ctl {
            Some(ctl) if ctl.stats_live.load(Ordering::Relaxed) => {
                let Some(mut j) = self.journal.job_bare(id)? else { return Ok(None) };
                apply_stats(&mut j, &ctl.stats.lock().unwrap());
                let live = ctl.live.lock().unwrap();
                j.done_bytes += live.values().map(|v| v.0).sum::<u64>();
                j.rate_bps = live.values().map(|v| v.1).sum();
                Ok(Some(j))
            }
            _ => self.journal.job(id),
        }
    }

    pub fn emit_job(&self, id: JobId) {
        if let Ok(Some(j)) = self.job_view(id) {
            self.emit(Event::Job(Box::new(j)));
        }
    }

    pub async fn backend(&self, remote: &str) -> Result<DynBackend> {
        let mut g = self.backends.lock().await;
        if let Some(b) = g.get(remote) {
            return Ok(b.clone());
        }
        let b = self
            .resolver
            .backend(remote)
            .await
            .map_err(|e| if remote.is_empty() { e } else { e.context(format!("cannot connect to {remote}")) })?;
        g.insert(remote.to_string(), b.clone());
        Ok(b)
    }

    /// Put a question to the user and wait for the answer.
    pub async fn ask(
        &self,
        job: JobId,
        item: Option<ItemId>,
        kind: QuestionKind,
        choices: Vec<Choice>,
        can_apply_to_all: bool,
        stop: &CancellationToken,
    ) -> Result<Answer> {
        let id = self.next_question.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        let q = Question { id, job_id: job, item_id: item, kind, choices, can_apply_to_all };
        self.questions.lock().unwrap().insert(id, (q.clone(), tx));
        self.emit(Event::Question(Box::new(q)));
        let r = tokio::select! {
            a = rx => a.map_err(|_| Error::cancelled()),
            _ = stop.cancelled() => Err(Error::cancelled()),
            _ = self.shutdown.cancelled() => Err(Error::cancelled()),
        };
        self.questions.lock().unwrap().remove(&id);
        self.emit(Event::QuestionClosed { id });
        r
    }

    fn close_questions(&self, job: JobId) {
        self.questions.lock().unwrap().retain(|_, (q, _)| q.job_id != job);
    }

    pub fn endpoint_sem(&self, remote: &str) -> Option<Arc<Semaphore>> {
        let n = *self.settings.read().unwrap().endpoint_connections.get(remote)?;
        Some(
            self.endpoint_sems
                .lock()
                .unwrap()
                .entry(remote.to_string())
                .or_insert_with(|| Arc::new(Semaphore::new(n.max(1))))
                .clone(),
        )
    }
}

/// Handle to the running engine. Cheap to clone.
#[derive(Clone)]
pub struct Engine {
    pub(crate) inner: Arc<Inner>,
}

impl Engine {
    /// Start the engine on the current Tokio runtime. Jobs that were running
    /// when the previous process ended continue automatically, except
    /// interrupted emulated moves, which ask first (REN-4).
    pub fn open(journal: Journal, resolver: Arc<dyn Resolver>, settings: EngineSettings) -> Result<Engine> {
        let (_resume, interrupted) = journal.recover()?;
        let (events, _) = broadcast::channel(8192);
        let inner = Arc::new(Inner {
            journal,
            resolver,
            events,
            large: Arc::new(Semaphore::new(settings.parallel_large_files.max(1))),
            small: Arc::new(Semaphore::new(settings.parallel_small_files.max(1))),
            lanes: Mutex::new((settings.parallel_large_files.max(1), settings.parallel_small_files.max(1))),
            down: Bucket::new(settings.limit_down_bps),
            up: Bucket::new(settings.limit_up_bps),
            memory: MemoryBudget::new(settings.memory_bytes),
            settings: RwLock::new(settings),
            active: Mutex::new(HashMap::new()),
            questions: Mutex::new(HashMap::new()),
            next_question: AtomicU64::new(1),
            wake: Notify::new(),
            backends: tokio::sync::Mutex::new(HashMap::new()),
            endpoint_sems: Mutex::new(HashMap::new()),
            shutdown: CancellationToken::new(),
        });
        tokio::spawn(scheduler(inner.clone()));
        for id in interrupted {
            tokio::spawn(crate::moves::interrupted_move(inner.clone(), id));
        }
        Ok(Engine { inner })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.inner.events.subscribe()
    }

    /// Queue a job. Batch jobs have their actions journaled here, so the
    /// stored description stays small.
    pub async fn submit(&self, mut spec: JobSpec) -> Result<JobId> {
        if spec.label.is_empty() {
            spec.label = default_label(&spec);
        }
        if spec.kind == JobKind::Batch {
            let actions = std::mem::take(&mut spec.actions);
            // Kept per item, not in the job.
            let expected = std::mem::take(&mut spec.expected);
            let id = self.inner.journal.insert_job(&spec)?;
            spec.expected = expected;
            // Hidden from the scheduler until its items are in.
            self.inner.journal.set_job_state(id, JobState::Paused, None)?;
            if let Err(e) = crate::scan::journal_actions(&self.inner, id, &spec, actions).await {
                let _ = self.inner.journal.remove_job(id);
                return Err(e);
            }
            self.inner.journal.set_scan_done(id, None)?;
            self.inner.journal.set_job_state(id, JobState::Queued, None)?;
            self.inner.emit_job(id);
            self.inner.wake.notify_one();
            return Ok(id);
        }
        validate(&spec)?;
        let id = self.inner.journal.insert_job(&spec)?;
        self.inner.emit_job(id);
        self.inner.wake.notify_one();
        Ok(id)
    }

    pub fn jobs(&self) -> Result<Vec<JobView>> {
        let mut out = vec![];
        for id in self.inner.journal.job_ids()? {
            if let Some(j) = self.inner.job_view(id)? {
                out.push(j);
            }
        }
        Ok(out)
    }

    pub fn job(&self, id: JobId) -> Result<Option<JobView>> {
        self.inner.job_view(id)
    }

    pub fn items(&self, job: JobId, offset: u64, limit: u64) -> Result<Vec<ItemView>> {
        Ok(self.inner.journal.items(job, offset, limit)?.into_iter().map(|r| r.view).collect())
    }

    pub fn failed_items(&self, job: JobId, limit: u64) -> Result<Vec<ItemView>> {
        Ok(self.inner.journal.items_in_state(job, ItemState::Failed, limit)?.into_iter().map(|r| r.view).collect())
    }

    pub fn item(&self, id: ItemId) -> Result<Option<ItemView>> {
        Ok(self.inner.journal.item(id)?.map(|r| r.view))
    }

    pub fn pending_questions(&self) -> Vec<Question> {
        let mut v: Vec<Question> = self.inner.questions.lock().unwrap().values().map(|(q, _)| q.clone()).collect();
        v.sort_by_key(|q| q.id);
        v
    }

    pub fn answer(&self, question: u64, answer: Answer) -> Result<()> {
        let entry = self.inner.questions.lock().unwrap().remove(&question);
        match entry {
            Some((_, tx)) => {
                let _ = tx.send(answer);
                Ok(())
            }
            None => Err(Error::not_found("that question is no longer open")),
        }
    }

    fn need_job(&self, id: JobId) -> Result<JobView> {
        self.inner.journal.job_bare(id)?.ok_or_else(|| Error::not_found(format!("job {id}")))
    }

    pub fn pause(&self, id: JobId) -> Result<()> {
        if let Some(ctl) = self.inner.active.lock().unwrap().get(&id) {
            ctl.requeue.store(false, Ordering::SeqCst);
            if ctl.intent.load(Ordering::SeqCst) == RUN {
                ctl.intent.store(PAUSE, Ordering::SeqCst);
                ctl.stop.cancel();
            }
            return Ok(());
        }
        if self.need_job(id)?.state == JobState::Queued {
            self.inner.journal.set_job_state(id, JobState::Paused, None)?;
            self.inner.emit_job(id);
        }
        Ok(())
    }

    /// Continue a paused job, retry a failed one, or resume an interrupted move.
    pub fn resume(&self, id: JobId) -> Result<()> {
        if let Some(ctl) = self.inner.active.lock().unwrap().get(&id) {
            if ctl.intent.load(Ordering::SeqCst) == PAUSE {
                ctl.requeue.store(true, Ordering::SeqCst);
            }
            self.inner.journal.restate_items(id, &[ItemState::Paused], ItemState::Queued, false)?;
            return Ok(());
        }
        let job = self.need_job(id)?;
        match job.state {
            JobState::NeedsAttention => {
                let open = self
                    .pending_questions()
                    .into_iter()
                    .find(|q| q.job_id == id && matches!(q.kind, QuestionKind::InterruptedMove { .. }));
                if let Some(q) = open {
                    return self.answer(q.id, Answer { choice: Choice::ResumeMove, apply_to_all: false });
                }
                if self.inner.journal.stats(id)?.expired_items > 0 {
                    return Err(Error::new(
                        ErrorKind::LinkExpired,
                        "the download link has expired: supply a new link to continue",
                    ));
                }
                self.requeue(id, &[ItemState::Paused])
            }
            JobState::Paused => self.requeue(id, &[ItemState::Paused]),
            JobState::PartlyFailed | JobState::Failed | JobState::Cancelled => self.retry(id),
            _ => Ok(()),
        }
    }

    fn requeue(&self, id: JobId, from: &[ItemState]) -> Result<()> {
        self.inner.journal.restate_items(id, from, ItemState::Queued, false)?;
        if !self.inner.active.lock().unwrap().contains_key(&id) {
            self.inner.journal.set_job_state(id, JobState::Queued, None)?;
            self.inner.emit_job(id);
        }
        self.inner.wake.notify_one();
        Ok(())
    }

    /// Queue failed and cancelled items again.
    pub fn retry(&self, id: JobId) -> Result<()> {
        self.need_job(id)?;
        self.requeue(id, &[ItemState::Failed, ItemState::Cancelled, ItemState::Paused])
    }

    pub fn cancel(&self, id: JobId) -> Result<()> {
        if let Some(ctl) = self.inner.active.lock().unwrap().get(&id) {
            ctl.cancel_all();
            return Ok(());
        }
        let job = self.need_job(id)?;
        if job.state.is_finished() {
            return Ok(());
        }
        self.inner.close_questions(id);
        let inner = self.inner.clone();
        // Mark first so the scheduler cannot pick it up, then clean up partial files.
        self.inner.journal.set_job_state(id, JobState::Cancelled, None)?;
        tokio::spawn(async move {
            crate::exec::cancel_cleanup(&inner, id).await;
            inner.emit_job(id);
        });
        Ok(())
    }

    /// Roll back an interrupted emulated move (REN-4).
    pub fn roll_back(&self, id: JobId) -> Result<()> {
        let open = self
            .pending_questions()
            .into_iter()
            .find(|q| q.job_id == id && matches!(q.kind, QuestionKind::InterruptedMove { .. }));
        match open {
            Some(q) => self.answer(q.id, Answer { choice: Choice::RollBack, apply_to_all: false }),
            None => Err(Error::other("this job is not an interrupted move")),
        }
    }

    pub fn pause_item(&self, id: ItemId) -> Result<()> {
        let row = self.inner.journal.item(id)?.ok_or_else(|| Error::not_found(format!("item {id}")))?;
        if let Some(ctl) = self.inner.active.lock().unwrap().get(&row.view.job_id)
            && let Some(ic) = ctl.items.lock().unwrap().get(&id)
        {
            ic.pause.store(true, Ordering::SeqCst);
            ic.token.cancel();
            return Ok(());
        }
        if row.view.state == ItemState::Queued {
            self.inner.journal.restate_item(id, ItemState::Paused)?;
            self.emit_item(id);
        }
        Ok(())
    }

    /// Resume a paused item or retry a failed one.
    pub fn resume_item(&self, id: ItemId) -> Result<()> {
        let row = self.inner.journal.item(id)?.ok_or_else(|| Error::not_found(format!("item {id}")))?;
        if matches!(row.view.state, ItemState::Paused | ItemState::Failed | ItemState::Cancelled) {
            self.inner.journal.restate_item(id, ItemState::Queued)?;
            self.emit_item(id);
            let job = row.view.job_id;
            if !self.inner.active.lock().unwrap().contains_key(&job) {
                self.inner.journal.set_job_state(job, JobState::Queued, None)?;
                self.inner.emit_job(job);
            }
            self.inner.wake.notify_one();
        }
        Ok(())
    }

    fn emit_item(&self, id: ItemId) {
        if let Ok(Some(r)) = self.inner.journal.item(id) {
            self.inner.emit(Event::Item(Box::new(r.view)));
        }
    }

    /// XFER-8: continue an expired download from a fresh link.
    pub async fn renew_link(&self, id: JobId, url: UrlSource) -> Result<()> {
        let mut job = self.need_job(id)?;
        if job.kind != JobKind::Download {
            return Err(Error::other("only downloads have a link to renew"));
        }
        job.spec.url = Some(url);
        self.inner.journal.set_job_spec(id, &job.spec)?;
        let ctl = self.inner.active.lock().unwrap().get(&id).cloned();
        if let Some(ctl) = ctl {
            *ctl.http.lock().await = None;
        }
        self.requeue(id, &[ItemState::LinkExpired, ItemState::Failed, ItemState::Paused])
    }

    /// Move `id` before `before` in the queue, or to the end.
    pub fn reorder(&self, id: JobId, before: Option<JobId>) -> Result<()> {
        // Every waiting job may have a new place now.
        self.inner.journal.reorder(id, before)?;
        self.inner.emit_job(id);
        for other in self.inner.journal.queued_jobs()? {
            if other != id {
                self.inner.emit_job(other);
            }
        }
        self.inner.wake.notify_one();
        Ok(())
    }

    /// Forget a job that is not running.
    pub fn remove(&self, id: JobId) -> Result<()> {
        if self.inner.active.lock().unwrap().contains_key(&id) {
            return Err(Error::other("stop the job before removing it"));
        }
        self.inner.close_questions(id);
        self.inner.journal.remove_job(id)?;
        self.inner.emit(Event::JobRemoved { id });
        Ok(())
    }

    pub fn clear_finished(&self) -> Result<usize> {
        let ids = self.inner.journal.finished_jobs()?;
        for id in &ids {
            self.remove(*id)?;
        }
        Ok(ids.len())
    }

    /// XFER-20: change a running job's speed limit (0 = unlimited).
    pub fn set_job_limit(&self, id: JobId, bps: u64) -> Result<()> {
        let mut job = self.need_job(id)?;
        job.spec.options.limit_bps = bps;
        self.inner.journal.set_job_spec(id, &job.spec)?;
        if let Some(ctl) = self.inner.active.lock().unwrap().get(&id) {
            ctl.bucket.set_rate(bps);
        }
        self.inner.emit_job(id);
        Ok(())
    }

    pub fn settings(&self) -> EngineSettings {
        self.inner.settings.read().unwrap().clone()
    }

    /// Apply new settings; limits take effect on transfers already running.
    pub fn set_settings(&self, s: EngineSettings) {
        self.inner.down.set_rate(s.limit_down_bps);
        self.inner.up.set_rate(s.limit_up_bps);
        {
            let mut lanes = self.inner.lanes.lock().unwrap();
            resize(&self.inner.large, &mut lanes.0, s.parallel_large_files.max(1));
            resize(&self.inner.small, &mut lanes.1, s.parallel_small_files.max(1));
        }
        self.inner.endpoint_sems.lock().unwrap().clear();
        *self.inner.settings.write().unwrap() = s;
        self.inner.wake.notify_one();
    }

    /// A connected backend, shared with running jobs (for browsing).
    pub async fn backend(&self, remote: &str) -> Result<DynBackend> {
        self.inner.backend(remote).await
    }

    /// Forget a cached connection (after its profile was edited or removed).
    pub async fn forget_backend(&self, remote: &str) {
        let b = self.inner.backends.lock().await.remove(remote);
        if let Some(b) = b {
            b.close().await;
        }
    }

    /// Wait until the job stops making progress on its own: finished, paused
    /// or waiting for the user.
    pub async fn wait(&self, id: JobId) -> Result<JobView> {
        let mut rx = self.subscribe();
        loop {
            let j = self.job(id)?.ok_or_else(|| Error::not_found(format!("job {id}")))?;
            let active = self.inner.active.lock().unwrap().contains_key(&id);
            if !active && (j.state.is_finished() || j.state == JobState::Paused) {
                return Ok(j);
            }
            // Waiting for the user: either a question is open, or a link must be renewed.
            // (Between an answer and its effect neither holds, so keep waiting.)
            if j.state == JobState::NeedsAttention
                && (self.inner.questions.lock().unwrap().values().any(|(q, _)| q.job_id == id)
                    || (!active && self.inner.journal.stats(id)?.expired_items > 0))
            {
                return Ok(j);
            }
            tokio::select! {
                _ = rx.recv() => {}
                _ = tokio::time::sleep(Duration::from_millis(200)) => {}
            }
        }
    }

    /// True while any job is running or queued.
    pub fn is_busy(&self) -> bool {
        !self.inner.active.lock().unwrap().is_empty()
            || self.inner.journal.queued_jobs().map(|q| !q.is_empty()).unwrap_or(false)
    }

    /// Stop all work, keeping it resumable: the next start continues it.
    pub async fn shutdown(&self) {
        self.inner.shutdown.cancel();
        for ctl in self.inner.active.lock().unwrap().values() {
            ctl.intent.store(SHUTDOWN, Ordering::SeqCst);
            ctl.stop.cancel();
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while !self.inner.active.lock().unwrap().is_empty() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let backends: Vec<DynBackend> = self.inner.backends.lock().await.drain().map(|(_, b)| b).collect();
        for b in backends {
            b.close().await;
        }
    }
}

fn resize(sem: &Semaphore, current: &mut usize, want: usize) {
    if want > *current {
        sem.add_permits(want - *current);
    } else if want < *current {
        sem.forget_permits(*current - want);
    }
    *current = want;
}

fn validate(spec: &JobSpec) -> Result<()> {
    let bad = |m: &str| Err(Error::new(ErrorKind::InvalidPath, m.to_string()));
    match spec.kind {
        JobKind::Copy | JobKind::Move => {
            if spec.sources.is_empty() {
                return bad("nothing was selected");
            }
            match &spec.dest {
                None => bad("no destination was given"),
                Some(Dest::Exact(_)) if spec.sources.len() != 1 => bad("several items cannot be saved under one name"),
                _ => Ok(()),
            }
        }
        JobKind::Delete => {
            if spec.sources.is_empty() {
                return bad("nothing was selected");
            }
            if spec.sources.iter().any(|s| s.path.is_root()) {
                return bad("refusing to delete the top of a location");
            }
            Ok(())
        }
        JobKind::Download => {
            if spec.url.is_none() || spec.dest.is_none() {
                return bad("a download needs a link and a destination");
            }
            Ok(())
        }
        JobKind::Batch => Ok(()),
    }
}

fn default_label(spec: &JobSpec) -> String {
    let first = spec.sources.first().map(|s| s.name().to_string()).unwrap_or_default();
    let what = match spec.sources.len() {
        0 => String::new(),
        1 => first,
        n => format!("{first} and {} more", n - 1),
    };
    match spec.kind {
        JobKind::Copy => format!("Copy {what}"),
        JobKind::Move => match (&spec.dest, spec.sources.first()) {
            (Some(Dest::Exact(d)), Some(s)) if d.parent() == s.parent() => format!("Rename {what} to {}", d.name()),
            _ => format!("Move {what}"),
        },
        JobKind::Delete => format!("Delete {what}"),
        JobKind::Download => {
            let u = spec.url.as_ref().map(|u| ls_backends::http::redact_url(&u.url)).unwrap_or_default();
            format!("Download {u}")
        }
        JobKind::Batch => "Batch".into(),
    }
}

async fn scheduler(inner: Arc<Inner>) {
    loop {
        if inner.shutdown.is_cancelled() {
            break;
        }
        let max = inner.settings.read().unwrap().max_active_jobs.max(1);
        if let Ok(queued) = inner.journal.queued_jobs() {
            for id in queued {
                let (job, ctl) = {
                    let mut active = inner.active.lock().unwrap();
                    if active.len() >= max {
                        break;
                    }
                    if active.contains_key(&id) {
                        continue;
                    }
                    let Ok(Some(job)) = inner.journal.job_bare(id) else { continue };
                    let ctl = Arc::new(JobCtl::new(&job));
                    active.insert(id, ctl.clone());
                    (job, ctl)
                };
                let inner2 = inner.clone();
                tokio::spawn(async move {
                    let h = tokio::spawn(crate::exec::run_job(inner2.clone(), job, ctl));
                    if let Err(e) = h.await {
                        let _ =
                            inner2.journal.set_job_state(id, JobState::Failed, Some(&format!("internal error: {e}")));
                    }
                    inner2.active.lock().unwrap().remove(&id);
                    inner2.emit_job(id);
                    inner2.wake.notify_one();
                });
            }
        }
        tokio::select! {
            _ = inner.wake.notified() => {}
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            _ = inner.shutdown.cancelled() => break,
        }
    }
}
