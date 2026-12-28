//! The queue: a view-model fed by engine events, and the job list shown on
//! the Queue and Downloads pages.

use crate::bridge::Core;
use crate::dialogs::{self, TextPrompt};
use crate::format::{kind_label, percent, progress_line, state_label};
use crate::inspect::{self, Group, Grouping};
use crate::keys;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::{ContextMenuExt as _, PopupMenuItem};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::progress::Progress;
use gpui_kit::component::scroll::Scrollbar;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, StyledExt as _, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, InteractiveElement as _, IntoElement,
    ListAlignment, ListOffset, ListState, MouseButton, ParentElement as _, Render, Role, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, list, px,
};
use ls_engine::{
    Event, ItemId, ItemState, ItemView, JobId, JobKind, JobState, JobView, Progress as Live, Question, UrlSource,
};
use ls_ipc::Command;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

/// The height a job row is taken to have until it has been drawn, so the scroll bar is about right.
const ROW_HEIGHT_GUESS: f32 = 92.;
/// How many failed items are fetched when a job is expanded.
const FAILED_LIMIT: u64 = 200;

/// What a batch of engine events changed, for the parts of the UI that react to it.
#[derive(Debug, Clone, PartialEq)]
pub enum QueueEvent {
    JobFinished(Box<JobView>),
    /// A download appeared that this window did not add itself (browser helper, `lsync get`).
    DownloadArrived(Box<JobView>),
    QuestionOpened(Box<Question>),
    QuestionClosed(u64),
    SettingsChanged,
    /// A command could not be carried out.
    Problem(String),
    /// A batch that finished before it could be followed changed these folders.
    FoldersChanged(Vec<ls_engine::Location>),
    /// A synchronization ran: anything in or under these folders may have changed.
    TreesChanged(Vec<ls_engine::Location>),
}

/// Jobs and open questions as last reported by the engine. Pure data: no UI, no I/O.
#[derive(Default)]
pub struct QueueState {
    jobs: BTreeMap<JobId, JobView>,
    /// The jobs in the order of the engine's queue (UI-7). New jobs join at the end.
    order: Vec<JobId>,
    questions: Vec<Question>,
    /// Download jobs whose link ran out (XFER-8).
    expired: HashSet<JobId>,
    /// When this window started, in milliseconds since 1970. A download made
    /// before that was already there and is not announced.
    started_ms: i64,
    /// Jobs this window has seen, so each is looked at once however it turns up:
    /// in an event, or in a full list that was read while the event was on its way.
    known: HashSet<JobId>,
    /// Counts the events applied, to tell what a full list is older than.
    clock: u64,
    /// When each job was last changed or removed by an event, on that clock.
    touched: HashMap<JobId, u64>,
    removed: HashMap<JobId, u64>,
    /// Downloads this window asked for and has not seen in the queue yet.
    own_downloads: usize,
}

impl QueueState {
    /// A state for a window that started at `started_ms`.
    pub fn started_at(started_ms: i64) -> Self {
        Self { started_ms, ..Self::default() }
    }

    /// The reading of the clock to hand to [`Self::set_jobs`]: taken when the list is asked for.
    pub fn clock(&self) -> u64 {
        self.clock
    }

    /// The first time a job is seen: is it a download someone else just added?
    fn first_sight(&mut self, job: &JobView) -> Option<QueueEvent> {
        if !self.known.insert(job.id) || job.kind != JobKind::Download || job.created_ms < self.started_ms {
            return None;
        }
        if self.own_downloads > 0 {
            self.own_downloads -= 1;
            return None;
        }
        (!job.state.is_finished()).then(|| QueueEvent::DownloadArrived(Box::new(job.clone())))
    }

    /// Take a full list from the engine that was asked for when the clock read
    /// `asked_at`. Events that came in since then are newer than the list and win:
    /// a job they changed keeps their version, a job they removed stays away, and
    /// a job they added stays even if the list does not have it yet.
    pub fn set_jobs(&mut self, jobs: Vec<JobView>, asked_at: u64) -> Vec<QueueEvent> {
        let newer = |at: Option<&u64>| at.is_some_and(|at| *at > asked_at);
        let mut out = vec![];
        // The engine lists the jobs in the order of its queue.
        let mut order: Vec<JobId> = vec![];
        let mut next: BTreeMap<JobId, JobView> = BTreeMap::new();
        for job in jobs {
            if newer(self.removed.get(&job.id)) {
                continue;
            }
            order.push(job.id);
            let job = match self.jobs.remove(&job.id) {
                Some(mine) if newer(self.touched.get(&job.id)) => mine,
                _ => job,
            };
            out.extend(self.first_sight(&job));
            next.insert(job.id, job);
        }
        // What an event added after the list was asked for.
        for id in self.order.clone() {
            if let Some(job) = self.jobs.remove(&id)
                && newer(self.touched.get(&id))
            {
                order.push(id);
                next.insert(id, job);
            }
        }
        self.order = order;
        self.jobs = next;
        self.expired.retain(|id| self.jobs.contains_key(id));
        self.known.retain(|id| self.jobs.contains_key(id));
        self.touched.retain(|id, _| self.jobs.contains_key(id));
        self.removed.retain(|_, at| *at > asked_at);
        out
    }

    /// This window is about to add a download; it needs no "arrived" message.
    pub fn expect_own_download(&mut self) {
        self.own_downloads += 1;
    }

    /// The download this window asked for was refused, so it will not show up.
    pub fn own_download_failed(&mut self) {
        self.own_downloads = self.own_downloads.saturating_sub(1);
    }

    pub fn set_questions(&mut self, questions: Vec<Question>) -> Vec<QueueEvent> {
        let mut out = vec![];
        for q in questions {
            if !self.questions.iter().any(|x| x.id == q.id) {
                out.push(QueueEvent::QuestionOpened(Box::new(q.clone())));
                self.questions.push(q);
            }
        }
        out
    }

    /// Apply one engine event and say what, if anything, the UI must react to.
    pub fn apply(&mut self, event: Event) -> Option<QueueEvent> {
        match event {
            Event::Job(job) => {
                let was_finished = self.jobs.get(&job.id).is_some_and(|j| j.state.is_finished());
                if job.state != JobState::NeedsAttention {
                    self.expired.remove(&job.id);
                }
                let finished = !was_finished && job.state.is_finished();
                if !self.order.contains(&job.id) {
                    // A new job goes to the end of the queue. Ids count up, so a job whose first
                    // event comes late still gets its place before the jobs added after it.
                    let at = self.order.iter().rposition(|id| *id < job.id).map_or(0, |i| i + 1);
                    self.order.insert(at, job.id);
                }
                self.clock += 1;
                self.touched.insert(job.id, self.clock);
                self.removed.remove(&job.id);
                self.jobs.insert(job.id, (*job).clone());
                if let Some(arrived) = self.first_sight(&job) {
                    return Some(arrived);
                }
                finished.then_some(QueueEvent::JobFinished(job))
            }
            Event::Item(item) => {
                if item.state == ItemState::LinkExpired {
                    self.expired.insert(item.job_id);
                }
                None
            }
            Event::Progress { .. } => None,
            Event::Question(q) => {
                if self.questions.iter().any(|x| x.id == q.id) {
                    return None;
                }
                self.questions.push((*q).clone());
                Some(QueueEvent::QuestionOpened(q))
            }
            Event::QuestionClosed { id } => {
                let before = self.questions.len();
                self.questions.retain(|q| q.id != id);
                (before != self.questions.len()).then_some(QueueEvent::QuestionClosed(id))
            }
            Event::JobRemoved { id } => {
                self.jobs.remove(&id);
                self.clock += 1;
                self.removed.insert(id, self.clock);
                self.touched.remove(&id);
                self.known.remove(&id);
                self.order.retain(|j| *j != id);
                self.expired.remove(&id);
                self.questions.retain(|q| q.job_id != id);
                None
            }
            Event::SettingsChanged => Some(QueueEvent::SettingsChanged),
        }
    }

    /// As drawn: the jobs that are not finished in the order of the queue
    /// (the order they get their turn), then the finished ones, newest first.
    pub fn jobs(&self) -> impl Iterator<Item = &JobView> {
        let open = self.order.iter().filter_map(|id| self.jobs.get(id)).filter(|j| !j.state.is_finished());
        open.chain(self.jobs.values().rev().filter(|j| j.state.is_finished()))
    }

    /// The jobs whose place in the queue can still change, in queue order.
    pub fn movable(&self) -> Vec<JobId> {
        self.order.iter().filter(|id| self.jobs.get(id).is_some_and(|j| !j.state.is_finished())).copied().collect()
    }

    /// Put a job before another one, or at the end, as `Command::Reorder` does.
    pub fn move_before(&mut self, id: JobId, before: Option<JobId>) {
        if !self.order.contains(&id) || before == Some(id) {
            return;
        }
        self.order.retain(|j| *j != id);
        let at = before.and_then(|b| self.order.iter().position(|j| *j == b)).unwrap_or(self.order.len());
        self.order.insert(at, id);
    }
    pub fn job(&self, id: JobId) -> Option<&JobView> {
        self.jobs.get(&id)
    }
    #[cfg(test)]
    pub fn questions(&self) -> &[Question] {
        &self.questions
    }
    pub fn question_for(&self, job: JobId) -> Option<&Question> {
        self.questions.iter().find(|q| q.job_id == job)
    }
    /// Jobs that are transferring or preparing to.
    pub fn active_count(&self) -> usize {
        self.jobs.values().filter(|j| matches!(j.state, JobState::Running | JobState::Scanning)).count()
    }
    pub fn waiting_count(&self) -> usize {
        self.jobs.values().filter(|j| j.state == JobState::Queued).count()
    }
    /// Jobs that wait for the person: an open question, or a state only they can resolve.
    pub fn attention_count(&self) -> usize {
        let asked: HashSet<JobId> = self.questions.iter().map(|q| q.job_id).collect();
        let stuck =
            self.jobs.values().filter(|j| j.state == JobState::NeedsAttention && !asked.contains(&j.id)).count();
        asked.len() + stuck
    }
    /// Bytes per second across all running jobs.
    pub fn total_rate(&self) -> f64 {
        self.jobs.values().filter(|j| j.state == JobState::Running).map(|j| j.rate_bps).sum()
    }
    /// A download that waits for a fresh link rather than for an answer.
    pub fn needs_new_link(&self, job: &JobView) -> bool {
        job.kind == JobKind::Download
            && job.state == JobState::NeedsAttention
            && self.question_for(job.id).is_none()
            && (job.link_expired
                || self.expired.contains(&job.id)
                || job.error.as_deref().is_some_and(|e| e.contains("expired")))
    }
}

/// Things a person can do to a job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobCommand {
    Pause(JobId),
    Resume(JobId),
    Cancel(JobId),
    Retry(JobId),
    Remove(JobId),
    ClearFinished,
}

impl JobCommand {
    fn ipc(self) -> Command {
        match self {
            JobCommand::Pause(id) => Command::Pause { id },
            JobCommand::Resume(id) => Command::Resume { id },
            JobCommand::Cancel(id) => Command::Cancel { id },
            JobCommand::Retry(id) => Command::Retry { id },
            JobCommand::Remove(id) => Command::Remove { id },
            JobCommand::ClearFinished => Command::ClearFinished,
        }
    }
}

/// A move that is being put back the way it was. It goes on by itself, also
/// after a restart, so it is not something to pause, resume or answer.
pub fn rolling_back(job: &JobView) -> bool {
    job.rolling_back
}

/// The state of a job in words.
pub fn job_state_text(job: &JobView) -> &'static str {
    if rolling_back(job) { "Rolling back" } else { state_label(job.state) }
}

/// What a job row says under its name besides the progress: nothing for most jobs.
pub fn rolling_back_text() -> &'static str {
    "Putting the files back where they were. This goes on by itself, also after the app is restarted; there is nothing to resume."
}

/// Which buttons a job offers in its current state.
pub fn commands_for(job: &JobView) -> Vec<(&'static str, JobCommand)> {
    let id = job.id;
    if rolling_back(job) {
        return vec![];
    }
    match job.state {
        JobState::Queued | JobState::Scanning | JobState::Running => {
            vec![("Pause", JobCommand::Pause(id)), ("Cancel", JobCommand::Cancel(id))]
        }
        JobState::Paused => vec![("Resume", JobCommand::Resume(id)), ("Cancel", JobCommand::Cancel(id))],
        JobState::NeedsAttention => vec![("Cancel", JobCommand::Cancel(id))],
        JobState::PartlyFailed | JobState::Failed | JobState::Cancelled => {
            vec![("Retry", JobCommand::Retry(id)), ("Remove", JobCommand::Remove(id))]
        }
        JobState::Done => vec![("Remove", JobCommand::Remove(id))],
    }
}

/// The commands of one kind that the jobs allow right now.
pub fn all_of<'a>(jobs: impl Iterator<Item = &'a JobView>, wanted: fn(&JobCommand) -> bool) -> Vec<JobCommand> {
    jobs.flat_map(commands_for).map(|(_, command)| command).filter(wanted).collect()
}

/// The live queue, shared by the status bar and the job lists.
pub struct QueueModel {
    pub state: QueueState,
    failed: HashMap<JobId, Vec<ItemView>>,
    /// UI-8: the last progress of every file that is being transferred.
    live: HashMap<(JobId, ItemId), Live>,
    /// UI-8: the speed of a running job, about once a second, newest last.
    speeds: HashMap<JobId, (Instant, VecDeque<f64>)>,
}

/// How many speed measurements are kept for a job.
const SPEED_SAMPLES: usize = 60;

impl EventEmitter<QueueEvent> for QueueModel {}

impl QueueModel {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let this = Self {
            state: QueueState::started_at(chrono::Utc::now().timestamp_millis()),
            failed: HashMap::new(),
            live: HashMap::new(),
            speeds: HashMap::new(),
        };
        this.reload(cx);
        this
    }

    /// Ask the engine for all jobs and open questions.
    pub fn reload(&self, cx: &mut Context<Self>) {
        let core = Core::get(cx).clone();
        let session = core.session.clone();
        let load = core.spawn(async move { (session.jobs().await, session.questions().await) });
        // Events that arrive while the list is on its way are newer than the list.
        let asked_at = self.state.clock();
        cx.spawn(async move |this, cx| {
            let Ok((jobs, questions)) = load.await else { return };
            this.update(cx, |this, cx| {
                match jobs {
                    Ok(jobs) => {
                        for e in this.state.set_jobs(jobs, asked_at) {
                            cx.emit(e);
                        }
                    }
                    Err(e) => cx.emit(QueueEvent::Problem(format!("The queue could not be read: {e}"))),
                }
                for e in this.state.set_questions(questions.unwrap_or_default()) {
                    cx.emit(e);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Apply one batch from the engine; observers are told once.
    pub fn apply_batch(&mut self, events: Vec<Event>, cx: &mut Context<Self>) {
        for e in events {
            self.log_event(&e);
            if let Event::Job(j) = &e
                && !j.state.is_finished()
            {
                // A retry makes the fetched failures stale.
                self.failed.remove(&j.id);
            }
            if let Event::JobRemoved { id } = &e {
                self.failed.remove(id);
                self.speeds.remove(id);
                self.live.retain(|(job, _), _| job != id);
            }
            match &e {
                Event::Progress { job_id, item_id, progress } => {
                    self.live.insert((*job_id, *item_id), progress.clone());
                }
                Event::Item(item) if item.state != ItemState::Running => {
                    self.live.remove(&(item.job_id, item.id));
                }
                Event::Job(j) if j.state == JobState::Running => {
                    let (at, samples) = self
                        .speeds
                        .entry(j.id)
                        .or_insert_with(|| (Instant::now() - Duration::from_secs(2), VecDeque::new()));
                    if at.elapsed() >= Duration::from_millis(950) {
                        *at = Instant::now();
                        samples.push_back(j.rate_bps);
                        if samples.len() > SPEED_SAMPLES {
                            samples.pop_front();
                        }
                    }
                }
                Event::Job(j) if j.state.is_finished() => self.live.retain(|(job, _), _| *job != j.id),
                _ => {}
            }
            if let Some(change) = self.state.apply(e) {
                cx.emit(change);
            }
        }
        cx.notify();
    }

    /// UI-16: what the engine reports goes to the session log, so a failure has its raw lines.
    fn log_event(&self, event: &Event) {
        match event {
            Event::Job(job) => {
                let before = self.state.job(job.id).map(|j| j.state);
                if before != Some(job.state) {
                    let level = match job.state {
                        JobState::Failed | JobState::PartlyFailed => crate::log::Level::Error,
                        JobState::NeedsAttention => crate::log::Level::Warning,
                        _ => crate::log::Level::Info,
                    };
                    let mut text = format!("{} “{}” is now {}", kind_label(job.kind), job.label, job.state.as_str());
                    if let Some(error) = job.error.as_deref().filter(|e| !e.is_empty()) {
                        text.push_str(&format!(": {error}"));
                    }
                    crate::log::record(level, "queue", Some(job.id), &text);
                }
            }
            Event::Item(item) => {
                if let Some(error) = item.error.as_deref().filter(|e| !e.is_empty()) {
                    let text = format!("{} ({}): {error}", item.display_name(), item.state.as_str());
                    crate::log::error("transfer", Some(item.job_id), &text);
                }
            }
            Event::Question(q) => {
                let text = format!("waiting for an answer: {}", dialogs::question_title(&q.kind));
                crate::log::record(crate::log::Level::Warning, "queue", Some(q.job_id), &text);
            }
            _ => {}
        }
    }

    /// Pause everything that is running or waiting (the tray's "Pause all").
    pub fn pause_all(&self, cx: &mut Context<Self>) {
        for command in all_of(self.state.jobs(), |c| matches!(c, JobCommand::Pause(_))) {
            self.run(command, cx);
        }
    }

    /// Continue everything that was paused.
    pub fn resume_all(&self, cx: &mut Context<Self>) {
        for command in all_of(self.state.jobs(), |c| matches!(c, JobCommand::Resume(_))) {
            self.run(command, cx);
        }
    }

    pub fn run(&self, command: JobCommand, cx: &mut Context<Self>) {
        self.call(command.ipc(), cx);
    }

    /// XFER-8: continue an expired download from a fresh link.
    pub fn renew_link(&self, id: JobId, url: String, cx: &mut Context<Self>) {
        let old = self.state.job(id).and_then(|j| j.spec.url.clone()).unwrap_or_default();
        self.call(Command::RenewLink { id, url: Box::new(UrlSource { url, ..old }) }, cx);
    }

    fn call(&self, command: Command, cx: &mut Context<Self>) {
        let core = Core::get(cx).clone();
        let session = core.session.clone();
        let done = core.spawn(async move { session.call(command).await });
        cx.spawn(async move |this, cx| {
            let result = done.await;
            this.update(cx, |_, cx| {
                if let Ok(Err(e)) = result {
                    cx.emit(QueueEvent::Problem(e.message));
                }
            })
            .ok();
        })
        .detach();
    }

    /// UI-8: the speed measurements of a job, oldest first.
    pub fn speed_samples(&self, job: JobId) -> Vec<f64> {
        self.speeds.get(&job).map(|(_, s)| s.iter().copied().collect()).unwrap_or_default()
    }

    /// Everything the engine last said about the files of a job that are being transferred.
    #[cfg(test)]
    pub fn live_of(&self, job: JobId) -> Vec<&Live> {
        self.live.iter().filter(|((j, _), _)| *j == job).map(|(_, live)| live).collect()
    }

    /// UI-8: what the engine last said about a file that is being transferred.
    pub fn live_progress(&self, job: JobId, item: ItemId) -> Option<&Live> {
        self.live.get(&(job, item))
    }

    /// UI-7: give a job another place in the queue. The list follows at once;
    /// the engine's own order is read again when it has answered.
    pub fn reorder(&mut self, id: JobId, before: Option<JobId>, cx: &mut Context<Self>) {
        self.state.move_before(id, before);
        cx.notify();
        let core = Core::get(cx).clone();
        let session = core.session.clone();
        let done = core.spawn(async move { session.call(Command::Reorder { id, before }).await });
        cx.spawn(async move |this, cx| {
            let result = done.await;
            this.update(cx, |this, cx| {
                if let Ok(Err(e)) = result {
                    cx.emit(QueueEvent::Problem(format!("The job could not be moved in the queue: {}", e.message)));
                }
                this.reload(cx);
            })
            .ok();
        })
        .detach();
    }

    /// UI-7: change the speed limit of one job, also while it runs. 0 is no limit.
    pub fn set_job_limit(&mut self, id: JobId, bps: u64, cx: &mut Context<Self>) {
        let core = Core::get(cx).clone();
        let session = core.session.clone();
        let done = core.spawn(async move { session.call(Command::SetJobLimit { id, bps }).await });
        cx.spawn(async move |this, cx| {
            let result = done.await;
            this.update(cx, |this, cx| {
                if let Ok(Err(e)) = result {
                    cx.emit(QueueEvent::Problem(format!("The speed limit could not be set: {}", e.message)));
                }
                // The job's own record shows the new limit.
                this.reload(cx);
            })
            .ok();
        })
        .detach();
    }

    pub fn failed_items(&self, job: JobId) -> Option<&[ItemView]> {
        self.failed.get(&job).map(Vec::as_slice)
    }

    pub fn load_failed(&mut self, job: JobId, cx: &mut Context<Self>) {
        let core = Core::get(cx).clone();
        let session = core.session.clone();
        let load = core.spawn(async move { session.failed_items(job, FAILED_LIMIT).await });
        cx.spawn(async move |this, cx| {
            let Ok(result) = load.await else { return };
            this.update(cx, |this, cx| {
                match result {
                    Ok(items) => {
                        this.failed.insert(job, items);
                    }
                    Err(e) => cx.emit(QueueEvent::Problem(format!("The failed items could not be read: {e}"))),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}

/// Handle to the shared queue.
#[derive(Clone)]
pub struct SharedQueue(pub Entity<QueueModel>);

impl gpui_kit::Global for SharedQueue {}

impl SharedQueue {
    pub fn get(cx: &App) -> Entity<QueueModel> {
        cx.global::<SharedQueue>().0.clone()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobFilter {
    All,
    Downloads,
}

impl JobFilter {
    pub fn accepts(self, job: &JobView) -> bool {
        match self {
            JobFilter::All => true,
            JobFilter::Downloads => job.kind == JobKind::Download,
        }
    }
}

/// The list of jobs with their controls. Used by the Queue page (all jobs)
/// and the Downloads page (downloads only).
pub struct JobList {
    queue: Entity<QueueModel>,
    filter: JobFilter,
    expanded: HashSet<JobId>,
    /// UI-17: the list is one stop for Tab; keys act on the selected job.
    pub focus: FocusHandle,
    selected: Option<JobId>,
    /// UI-11: how the list is divided, and which groups are folded away.
    grouping: Grouping,
    folded: HashSet<String>,
    /// What the list draws, top to bottom. Only the rows on screen are built
    /// (the list is virtual), so a queue of thousands of jobs draws as fast as a short one.
    entries: Vec<Entry>,
    /// The queue, the groups or the folds changed since `entries` was made.
    stale: bool,
    list: ListState,
    _subscriptions: Vec<Subscription>,
}

/// One row of the job list.
#[derive(Debug, Clone, PartialEq)]
enum Entry {
    /// UI-11: the heading of a group, with its count.
    Heading {
        key: String,
        heading: String,
    },
    Job(JobId),
}

/// What a job row carries while it is dragged to another place in the queue (UI-7).
#[derive(Debug, Clone)]
pub struct DraggedJob {
    pub id: JobId,
    pub title: SharedString,
}

struct JobDragPreview(SharedString);

impl Render for JobDragPreview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        div()
            .px_2()
            .py_1()
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.border)
            .bg(theme.background)
            .text_sm()
            .child(format!("Move “{}”", self.0))
    }
}

/// Where the selection moves in the job list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Next,
    Previous,
    First,
    Last,
}

/// The job that is selected after a step. `ids` are the jobs as drawn, top to bottom.
pub fn step_selection(ids: &[JobId], selected: Option<JobId>, step: Step) -> Option<JobId> {
    let at = selected.and_then(|s| ids.iter().position(|id| *id == s));
    let last = ids.len().checked_sub(1)?;
    let next = match (step, at) {
        (Step::First, _) | (Step::Next, None) => 0,
        (Step::Last, _) | (Step::Previous, None) => last,
        (Step::Next, Some(i)) => (i + 1).min(last),
        (Step::Previous, Some(i)) => i.saturating_sub(1),
    };
    Some(ids[next])
}

/// What a job's name is for people and screen readers.
pub fn job_title(job: &JobView) -> String {
    if job.label.is_empty() { format!("{} #{}", kind_label(job.kind), job.id) } else { job.label.clone() }
}

impl JobList {
    pub fn new(filter: JobFilter, cx: &mut Context<Self>) -> Self {
        let queue = SharedQueue::get(cx);
        let observe = cx.observe(&queue, |this: &mut Self, _, cx| {
            this.stale = true;
            cx.notify();
        });
        // The categories of the settings decide the groups.
        let settings = cx.observe(&crate::bridge::Shared::get(cx), |this: &mut Self, _, cx| {
            this.stale = true;
            cx.notify();
        });
        Self {
            queue,
            filter,
            expanded: HashSet::new(),
            // A stop for Tab, so the list is reached without its shortcut too.
            focus: cx.focus_handle().tab_stop(true),
            selected: None,
            grouping: Grouping::None,
            folded: HashSet::new(),
            entries: vec![],
            stale: true,
            list: ListState::new(0, ListAlignment::Top, px(300.)),
            _subscriptions: vec![observe, settings],
        }
    }

    /// UI-11: the jobs of this list in their groups (one group when the list is not divided).
    pub fn groups(&self, cx: &App) -> Vec<Group> {
        let jobs: Vec<JobView> = self.queue.read(cx).state.jobs().filter(|j| self.filter.accepts(j)).cloned().collect();
        let downloads = &crate::bridge::Shared::get(cx).read(cx).settings.downloads;
        let names: Vec<String> = downloads.categories.iter().map(|c| c.name.clone()).collect();
        inspect::group_jobs(jobs, self.grouping, &names, |file| downloads.category_for(file).map(|c| c.name.clone()))
    }

    /// Bring `entries` up to date with the queue, the groups and the folds.
    fn refresh_entries(&mut self, cx: &App) {
        if !std::mem::take(&mut self.stale) {
            return;
        }
        let mut entries = vec![];
        for group in self.groups(cx) {
            if self.grouping != Grouping::None {
                entries.push(Entry::Heading { key: group.key.clone(), heading: group.heading() });
            }
            if !self.folded.contains(&group.key) {
                entries.extend(group.jobs.iter().map(|j| Entry::Job(j.id)));
            }
        }
        if entries.len() != self.entries.len() {
            // The list is told how many rows there are; it stays where it was scrolled to.
            let at = self.list.logical_scroll_top();
            self.list.reset_with_uniform_height(entries.len(), px(ROW_HEIGHT_GUESS));
            if at.item_ix < entries.len() {
                self.list.scroll_to(at);
            }
        }
        self.entries = entries;
    }

    /// Scroll so that the selected job can be seen (UI-17: the keyboard never works off screen).
    fn reveal_selected(&mut self, cx: &App) {
        self.refresh_entries(cx);
        if let Some(ix) = self.selected.and_then(|id| self.entries.iter().position(|e| *e == Entry::Job(id))) {
            // The list scrolls just as far as needed only where it knows every height on the way;
            // over rows that were never drawn it would stop far too early. There, go to the row itself.
            let top = self.list.logical_scroll_top().item_ix;
            if (top..=ix).all(|i| self.list.bounds_for_item(i).is_some()) {
                self.list.scroll_to_reveal_item(ix);
            } else {
                self.list.scroll_to(ListOffset { item_ix: ix, offset_in_item: px(0.) });
            }
        }
    }

    /// Whether the selected job is among the rows that are drawn now (tests ask).
    #[cfg(test)]
    pub fn selected_is_on_screen(&self) -> Option<bool> {
        let ix = self.selected.and_then(|id| self.entries.iter().position(|e| *e == Entry::Job(id)))?;
        let (row, view) = (self.list.bounds_for_item(ix)?, self.list.viewport_bounds());
        Some(row.top() >= view.top() - px(1.) && row.bottom() <= view.bottom() + px(1.))
    }

    /// UI-7: a job row was dropped on another: it goes before that one in the queue.
    fn drop_job(&mut self, dragged: JobId, onto: JobId, window: &mut Window, cx: &mut Context<Self>) {
        if dragged == onto {
            return;
        }
        let movable = self.queue.read(cx).state.movable();
        if !movable.contains(&dragged) || !movable.contains(&onto) {
            window.push_notification(
                Notification::info("Only jobs that have not finished have a place in the queue to move to."),
                cx,
            );
            return;
        }
        self.selected = Some(dragged);
        self.queue.update(cx, |q, cx| q.reorder(dragged, Some(onto), cx));
    }

    /// One row of the list, built when it comes on screen.
    fn render_entry(&mut self, ix: usize, cx: &mut Context<Self>) -> gpui_kit::AnyElement {
        match self.entries.get(ix).cloned() {
            None => div().into_any_element(),
            Some(Entry::Heading { key, heading }) => {
                // UI-11: a heading with the count; the arrow and the words say whether it is folded away.
                let folded = self.folded.contains(&key);
                let toggle = key.clone();
                div()
                    .w_full()
                    .px_2()
                    .py_1()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(
                        Button::new(SharedString::from(format!("group-{key}")))
                            .small()
                            .ghost()
                            .icon(if folded { IconName::ChevronRight } else { IconName::ChevronDown })
                            .label(heading.clone())
                            .accessibility_label(format!(
                                "{heading}, {}",
                                if folded { "folded away. Press to show." } else { "shown. Press to fold away." }
                            ))
                            .on_click(cx.listener(move |this, _, _, cx| this.toggle_group(&toggle, cx))),
                    )
                    .into_any_element()
            }
            Some(Entry::Job(id)) => {
                let queue = self.queue.read(cx);
                let Some(job) = queue.state.job(id).cloned() else { return div().into_any_element() };
                let extra = JobExtra {
                    question: queue.state.question_for(id).cloned(),
                    needs_link: queue.state.needs_new_link(&job),
                    failed: self.expanded.contains(&id).then(|| queue.failed_items(id).map(<[_]>::to_vec)).flatten(),
                };
                self.render_job(&job, extra, cx).into_any_element()
            }
        }
    }

    pub fn set_grouping(&mut self, grouping: Grouping, cx: &mut Context<Self>) {
        self.grouping = grouping;
        self.stale = true;
        cx.notify();
    }

    /// Fold a group away, or show it again.
    pub fn toggle_group(&mut self, key: &str, cx: &mut Context<Self>) {
        if !self.folded.remove(key) {
            self.folded.insert(key.to_string());
        }
        self.stale = true;
        cx.notify();
    }

    /// The jobs this list draws, top to bottom: those of the groups that are not folded away.
    fn shown(&self, cx: &App) -> Vec<JobView> {
        self.groups(cx).into_iter().filter(|g| !self.folded.contains(&g.key)).flat_map(|g| g.jobs).collect()
    }

    /// UI-7: move the selected job one place in the queue.
    fn move_selected(&mut self, up: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(job) = self.selected_job(cx) else {
            window.push_notification(Notification::info("Select a job first: use Up and Down."), cx);
            return;
        };
        if job.state.is_finished() {
            window.push_notification(
                Notification::info(format!(
                    "“{}” is {}, so it has no place in the queue any more.",
                    job_title(&job),
                    state_label(job.state).to_lowercase()
                )),
                cx,
            );
            return;
        }
        // Among the jobs of this list, so that a download passes the next download.
        let all = self.queue.read(cx).state.movable();
        let here: Vec<JobId> = all
            .iter()
            .filter(|id| self.queue.read(cx).state.job(**id).is_some_and(|j| self.filter.accepts(j)))
            .copied()
            .collect();
        let target = match inspect::reorder_target(&here, job.id, up) {
            // "The end" of this list is the place after its last job in the whole queue.
            Some(None) => {
                let last = here.last().and_then(|l| all.iter().position(|j| j == l));
                Some(last.and_then(|at| all.get(at + 1).copied()))
            }
            other => other,
        };
        match target {
            Some(before) => self.queue.update(cx, |q, cx| q.reorder(job.id, before, cx)),
            None => window.push_notification(
                Notification::info(if up { "That job is already first." } else { "That job is already last." }),
                cx,
            ),
        }
    }

    fn limit_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.selected_job(cx) {
            Some(job) if !job.state.is_finished() => inspect::open_job_limit(&job, window, cx),
            Some(_) => {
                window.push_notification(Notification::info("That job has finished; a limit would do nothing."), cx)
            }
            None => window.push_notification(Notification::info("Select a job first: use Up and Down."), cx),
        }
    }

    fn inspect_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.selected_job(cx) {
            Some(job) => {
                inspect::open_inspector(&job, window, cx);
            }
            None => window.push_notification(Notification::info("Select a job first: use Up and Down."), cx),
        }
    }

    /// The selected job, if it is still in the list.
    pub fn selected_job(&self, cx: &App) -> Option<JobView> {
        let id = self.selected?;
        self.queue.read(cx).state.job(id).filter(|j| self.filter.accepts(j)).cloned()
    }

    pub fn select(&mut self, job: Option<JobId>, cx: &mut Context<Self>) {
        self.selected = job;
        cx.notify();
    }

    fn step(&mut self, step: Step, cx: &mut Context<Self>) {
        let ids: Vec<JobId> = self.shown(cx).iter().map(|j| j.id).collect();
        self.selected = step_selection(&ids, self.selected_job(cx).map(|j| j.id), step);
        self.reveal_selected(cx);
        cx.notify();
    }

    /// Run a queue command on the selected job if the job allows it now; say why not otherwise.
    fn run_on_selected(
        &mut self,
        wanted: fn(&JobCommand) -> bool,
        verb: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(job) = self.selected_job(cx) else {
            window.push_notification(Notification::info("Select a job first: use Up and Down."), cx);
            return;
        };
        match commands_for(&job).into_iter().map(|(_, c)| c).find(wanted) {
            Some(command) => self.queue.update(cx, |q, cx| q.run(command, cx)),
            None if rolling_back(&job) => window.push_notification(Notification::info(rolling_back_text()), cx),
            None => window.push_notification(
                Notification::info(format!(
                    "“{}” is {}, so it cannot be {verb}.",
                    job_title(&job),
                    state_label(job.state)
                )),
                cx,
            ),
        }
    }

    /// Enter: what the job is waiting for, or what a finished download offers.
    fn main_action(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(job) = self.selected_job(cx) else { return };
        let queue = self.queue.read(cx);
        if let Some(q) = queue.state.question_for(job.id).cloned() {
            dialogs::open_question(&q, window, cx);
        } else if queue.state.needs_new_link(&job) {
            self.ask_new_link(job.id, window, cx);
        } else if job.kind == JobKind::Download && job.state == JobState::Done {
            self.open_result(job.id, false, cx);
        } else if job.failed_items > 0 {
            self.toggle_failed(job.id, cx);
        }
    }

    fn clear_finished(&mut self, cx: &mut Context<Self>) {
        if self.filter == JobFilter::All {
            self.queue.update(cx, |q, cx| q.run(JobCommand::ClearFinished, cx));
        } else {
            // Only the finished downloads, not everything else in the queue.
            let ids: Vec<JobId> = self.shown(cx).iter().filter(|j| j.state.is_finished()).map(|j| j.id).collect();
            self.queue.update(cx, |q, cx| {
                for id in ids {
                    q.run(JobCommand::Remove(id), cx);
                }
            });
        }
    }

    /// UI-16: the raw lines behind a job, with secrets removed.
    pub fn show_details(&mut self, id: JobId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(job) = self.queue.read(cx).state.job(id).cloned() else { return };
        let core = Core::get(cx).clone();
        let session = core.session.clone();
        let load = core.spawn(async move { session.items(id, 0, FAILED_LIMIT).await });
        cx.spawn_in(window, async move |_, cx| {
            let items = load.await.ok().and_then(Result::ok).unwrap_or_default();
            let _ = cx.update(|window, cx| {
                let (title, intro, lines) = job_details(&job, &items, &crate::log::lines_for_job(id));
                crate::logpage::open_details(title, intro, lines, window, cx);
            });
        })
        .detach();
    }

    fn toggle_failed(&mut self, job: JobId, cx: &mut Context<Self>) {
        if !self.expanded.remove(&job) {
            self.expanded.insert(job);
            self.queue.update(cx, |q, cx| q.load_failed(job, cx));
        }
        cx.notify();
    }

    fn ask_new_link(&mut self, job: JobId, window: &mut Window, cx: &mut Context<Self>) {
        let queue = self.queue.clone();
        dialogs::open_text_prompt(
            TextPrompt::new("Renew the download link", "Continue download")
                .description("The link for this download has expired. Paste a fresh link to the same file; what was already downloaded is kept.")
                .placeholder("https://"),
            window,
            cx,
            move |url, _, cx| {
                let url = url.trim().to_string();
                if !(url.starts_with("http://") || url.starts_with("https://")) {
                    return Err("Enter a link that starts with http:// or https://".into());
                }
                queue.update(cx, |q, cx| q.renew_link(job, url, cx));
                Ok(())
            },
            |_, _| {},
        );
    }

    /// Open the finished download, or the folder it is in.
    fn open_result(&mut self, job: JobId, reveal: bool, cx: &mut Context<Self>) {
        let core = Core::get(cx).clone();
        let session = core.session.clone();
        let load = core.spawn(async move { session.items(job, 0, 50).await });
        let queue = self.queue.clone();
        cx.spawn(async move |_, cx| {
            let Ok(Ok(items)) = load.await else { return };
            let path = items
                .iter()
                .filter_map(|i| i.dst.as_ref())
                .find(|d| d.is_local() && !d.path.is_root())
                .and_then(|d| ls_backends::LocalBackend::whole_machine().os_path(&d.path).ok())
                .map(plain_os_path);
            cx.update(|cx| match path {
                Some(p) if p.exists() => {
                    if reveal {
                        cx.reveal_path(&p);
                    } else {
                        cx.open_with_system(&p);
                    }
                }
                _ => queue.update(cx, |_, cx| {
                    cx.emit(QueueEvent::Problem(
                        "The downloaded file is no longer where it was saved. It may have been moved or deleted."
                            .into(),
                    ))
                }),
            });
        })
        .detach();
    }

    fn render_job(&self, job: &JobView, extra: JobExtra, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let id = job.id;
        let JobExtra { question, needs_link, failed } = extra;
        let expanded = self.expanded.contains(&id);
        let title: SharedString = job_title(job).into();
        let selected = self.selected == Some(id);
        let rolling_back = rolling_back(job);
        let row_name = format!("{title}, {}", job_state_text(job));
        let state_tag = match job.state {
            JobState::Done => Tag::success(),
            JobState::Failed | JobState::PartlyFailed => Tag::danger(),
            JobState::NeedsAttention => Tag::warning(),
            _ => Tag::secondary(),
        }
        .small()
        .child(job_state_text(job));

        let mut buttons = h_flex().gap_1().flex_shrink_0();
        if let Some(q) = question.clone() {
            buttons = buttons.child(
                Button::new(SharedString::from(format!("job-{id}-answer")))
                    .small()
                    .tab_stop(false)
                    .primary()
                    .label("Answer…")
                    .on_click(cx.listener(move |_, _, window, cx| dialogs::open_question(&q, window, cx))),
            );
        }
        if needs_link {
            buttons = buttons.child(
                Button::new(SharedString::from(format!("job-{id}-renew")))
                    .small()
                    .tab_stop(false)
                    .primary()
                    .label("Renew link…")
                    .on_click(cx.listener(move |this, _, window, cx| this.ask_new_link(id, window, cx))),
            );
        }
        if job.kind == JobKind::Download && job.state == JobState::Done {
            buttons = buttons
                .child(
                    Button::new(SharedString::from(format!("job-{id}-open-file")))
                        .small()
                        .tab_stop(false)
                        .label("Open file")
                        .on_click(cx.listener(move |this, _, _, cx| this.open_result(id, false, cx))),
                )
                .child(
                    Button::new(SharedString::from(format!("job-{id}-open-folder")))
                        .small()
                        .tab_stop(false)
                        .label("Open folder")
                        .on_click(cx.listener(move |this, _, _, cx| this.open_result(id, true, cx))),
                );
        }
        for (label, command) in commands_for(job) {
            buttons = buttons.child(
                Button::new(SharedString::from(format!("job-{id}-{}", label.to_ascii_lowercase())))
                    .small()
                    .tab_stop(false)
                    .label(label)
                    .accessibility_label(format!("{label} “{title}”"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.queue.update(cx, |q, cx| q.run(command, cx));
                    })),
            );
        }
        // UI-16: the raw lines behind a failure are one click away.
        if job.error.is_some() || job.failed_items > 0 || matches!(job.state, JobState::Failed | JobState::PartlyFailed)
        {
            buttons = buttons.child(
                Button::new(SharedString::from(format!("job-{id}-details")))
                    .small()
                    .tab_stop(false)
                    .label("Show details")
                    .tooltip("The log lines of this job, with passwords and keys removed (D)")
                    .on_click(cx.listener(move |this, _, window, cx| this.show_details(id, window, cx))),
            );
        }

        let theme = cx.theme();
        let running = matches!(job.state, JobState::Running | JobState::Scanning);
        let show_bar = !job.state.is_finished() || job.state == JobState::PartlyFailed;
        let failed_toggle = (job.failed_items > 0).then(|| {
            Button::new(SharedString::from(format!("job-{id}-failed")))
                .small()
                .tab_stop(false)
                .ghost()
                .icon(if expanded { IconName::ChevronDown } else { IconName::ChevronRight })
                .label(if expanded {
                    "Hide failed items".to_string()
                } else {
                    format!("Show {} failed", crate::format::items(job.failed_items as usize))
                })
                .on_click(cx.listener(move |this, _, _, cx| this.toggle_failed(id, cx)))
        });
        let failed_list = expanded.then(|| {
            let mut list = v_flex().gap_1().pl_4().text_sm();
            match failed.as_deref() {
                None => list = list.child(div().text_color(theme.muted_foreground).child("Reading the failed items…")),
                Some(items) => {
                    for item in items {
                        list = list.child(
                            h_flex()
                                .items_start()
                                .gap_2()
                                .child(Icon::new(IconName::CircleX).small().text_color(theme.danger))
                                .child(
                                    v_flex().min_w_0().child(div().child(item.display_name())).child(
                                        div()
                                            .text_color(theme.muted_foreground)
                                            .child(item.error.clone().unwrap_or_else(|| "Failed".into())),
                                    ),
                                ),
                        );
                    }
                    if job.failed_items > items.len() as u64 {
                        list = list.child(
                            div()
                                .text_color(theme.muted_foreground)
                                .child(format!("… and {} more", job.failed_items - items.len() as u64)),
                        );
                    }
                }
            }
            list
        });

        crate::ui::region(SharedString::from(format!("job-row-{id}")))
            // The list gives rows no width of their own; without this a long text sets it.
            .w_full()
            .min_w_0()
            .role(Role::ListItem)
            .aria_label(row_name)
            .aria_selected(selected)
            .v_flex()
            .gap_1()
            .p_3()
            .border_b_1()
            .border_color(theme.border)
            // The selected job has a bar and a mark as well as a tint.
            .border_l_4()
            .when(selected, |this| this.bg(theme.list_active).border_color(theme.foreground))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.focus.focus(window, cx);
                this.select(Some(id), cx);
            }))
            // UI-7: an unfinished job is dragged onto another to go before it. Alt+Up and
            // Alt+Down and the Move buttons do the same without a pointer.
            .when(!job.state.is_finished(), |this| {
                let dragged = DraggedJob { id, title: title.clone() };
                this.on_drag(dragged, |job: &DraggedJob, _, _, cx| {
                    let title = job.title.clone();
                    cx.new(|_| JobDragPreview(title))
                })
                .drag_over::<DraggedJob>(|style, _, _, cx| style.bg(cx.theme().drop_target))
                .on_drop(cx.listener(move |this, job: &DraggedJob, window, cx| this.drop_job(job.id, id, window, cx)))
            })
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, _, window, cx| {
                    this.focus.focus(window, cx);
                    this.select(Some(id), cx);
                }),
            )
            .child(
                h_flex()
                    .gap_2()
                    .when(selected, |this| this.child(Icon::new(IconName::ChevronRight).small()))
                    .child(div().text_xs().text_color(theme.muted_foreground).child(kind_label(job.kind)))
                    .child(div().flex_1().min_w_0().truncate().font_medium().child(title))
                    .child(state_tag)
                    .when(question.is_some() || needs_link, |this| {
                        this.child(
                            h_flex()
                                .gap_1()
                                .text_xs()
                                .text_color(theme.warning)
                                .child(Icon::new(IconName::TriangleAlert).small())
                                .child("Waiting for you"),
                        )
                    })
                    .child(buttons),
            )
            .when(show_bar, |this| {
                this.child(
                    Progress::new(("job-progress", id as u64))
                        .value(percent(job))
                        .loading(job.state == JobState::Scanning)
                        .accessibility_label(format!("{:.0}% done", percent(job))),
                )
            })
            .child(
                h_flex()
                    .gap_2()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(div().flex_1().min_w_0().truncate().child(progress_line(job)))
                    .when(running || show_bar, |this| this.child(format!("{:.0}%", percent(job)))),
            )
            .when_some(job.move_method.filter(|m| m.is_emulated(true)), |this, method| {
                this.child(
                    div()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child(format!("Move method: {}", method.describe())),
                )
            })
            .when(rolling_back, |this| {
                this.child(
                    crate::ui::text(SharedString::from(format!("job-{id}-rolling-back")), rolling_back_text())
                        .text_sm()
                        .text_color(theme.muted_foreground),
                )
            })
            .when_some(job.error.clone().filter(|e| !e.is_empty() && !rolling_back), |this, error| {
                this.child(
                    crate::ui::outcome(
                        SharedString::from(format!("job-{id}-error")),
                        false,
                        job_problem(job.state, &error),
                    )
                    .text_sm()
                    .text_color(theme.danger),
                )
            })
            .children(failed_toggle)
            .children(failed_list)
    }
}

/// UI-16: what went wrong with a job, what is safe, and what to do next.
pub fn job_problem(state: JobState, error: &str) -> String {
    let error = error.trim_end_matches('.');
    match state {
        JobState::Failed | JobState::PartlyFailed => format!(
            "{error}. Files that finished are kept. “Retry” continues with what is left; “Show details” has the full report."
        ),
        JobState::NeedsAttention => format!("{error}. Nothing more happens until you answer."),
        _ => format!("{error}."),
    }
}

/// The menu of the selected job: the same actions as its keys.
fn job_menu(menu: gpui_kit::component::menu::PopupMenu, job: Option<&JobView>) -> gpui_kit::component::menu::PopupMenu {
    let Some(job) = job else {
        return menu
            .item(PopupMenuItem::label("Select a job first"))
            .menu("Clear all finished jobs", Box::new(keys::ClearFinished));
    };
    let can = |wanted: fn(&JobCommand) -> bool| commands_for(job).iter().any(|(_, c)| wanted(c));
    let download_done = job.kind == JobKind::Download && job.state == JobState::Done;
    let paused = job.state == JobState::Paused;
    menu.item(PopupMenuItem::label(job_title(job)))
        .separator()
        .menu_with_disabled(
            if paused { "Resume" } else { "Pause" },
            Box::new(keys::JobPauseResume),
            !can(|c| matches!(c, JobCommand::Pause(_) | JobCommand::Resume(_))),
        )
        .menu_with_disabled("Cancel", Box::new(keys::JobCancel), !can(|c| matches!(c, JobCommand::Cancel(_))))
        .menu_with_disabled("Retry", Box::new(keys::JobRetry), !can(|c| matches!(c, JobCommand::Retry(_))))
        .menu_with_disabled(
            "Remove from the list",
            Box::new(keys::JobRemove),
            !can(|c| matches!(c, JobCommand::Remove(_))),
        )
        .separator()
        .menu_with_disabled("Open the file, or answer its question", Box::new(keys::JobMain), false)
        .menu_with_disabled("Open the folder", Box::new(keys::JobOpenFolder), !download_done)
        .menu_with_disabled("Show or hide failed items", Box::new(keys::JobFailedItems), job.failed_items == 0)
        .menu("Show details", Box::new(keys::JobDetails))
        .menu("Transfer details", Box::new(keys::JobInspect))
        .separator()
        .menu_with_disabled("Move earlier in the queue", Box::new(keys::JobMoveUp), job.state.is_finished())
        .menu_with_disabled("Move later in the queue", Box::new(keys::JobMoveDown), job.state.is_finished())
        .menu_with_disabled("Speed limit of this job…", Box::new(keys::JobLimit), job.state.is_finished())
        .menu("Speed limits for everything…", Box::new(keys::GlobalLimits))
        .separator()
        .menu("Clear all finished jobs", Box::new(keys::ClearFinished))
}

/// What the details of a job show: `(title, introduction, raw lines)`.
pub fn job_details(job: &JobView, items: &[ItemView], log: &[crate::log::Line]) -> (String, String, Vec<String>) {
    let title = format!("Details of “{}”", job_title(job));
    let mut lines = vec![format!("job {}: {}, {}", job.id, kind_label(job.kind), job.state.as_str())];
    if let Some(error) = job.error.as_deref().filter(|e| !e.is_empty()) {
        lines.push(format!("error: {error}"));
    }
    for item in items.iter().filter(|i| i.error.is_some()) {
        let from = item.src.as_ref().map(|l| l.to_string()).unwrap_or_default();
        let to = item.dst.as_ref().map(|l| format!(" -> {l}")).unwrap_or_default();
        lines.push(format!(
            "item {} ({}): {from}{to}: {}",
            item.id,
            item.state.as_str(),
            item.error.clone().unwrap_or_default()
        ));
    }
    lines.extend(log.iter().map(crate::log::Line::render));
    let intro = if lines.len() <= 1 {
        "Nothing more was recorded for this job in this session.".to_string()
    } else {
        "What the transfer code reported for this job, oldest last. This is the text to send when asking for help."
            .to_string()
    };
    (title, intro, lines)
}

/// What a job row needs from the queue besides the job itself.
struct JobExtra {
    question: Option<Question>,
    needs_link: bool,
    failed: Option<Vec<ItemView>>,
}

/// `\\?\C:\x` is what the file layer uses; the shell wants `C:\x`.
pub fn plain_os_path(p: std::path::PathBuf) -> std::path::PathBuf {
    let s = p.to_string_lossy();
    match s.strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with("UNC") => rest.into(),
        _ => p,
    }
}

impl Render for JobList {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let has_keyboard = self.focus.is_focused(window);
        let queue_entity = self.queue.clone();
        let queue = queue_entity.read(cx);
        let (mut total, mut finished, mut failed) = (0usize, 0usize, 0usize);
        for job in queue.state.jobs().filter(|j| self.filter.accepts(j)) {
            total += 1;
            finished += usize::from(job.state.is_finished());
            failed += usize::from(matches!(job.state, JobState::Failed | JobState::PartlyFailed));
        }
        let open = total - finished;
        let summary = format!("{open} in progress or waiting  ·  {failed} failed  ·  {finished} finished");
        let empty_text = match self.filter {
            JobFilter::All => "Nothing is queued. Copy or move files on the Files page, or add a download.",
            JobFilter::Downloads => "No downloads yet. Paste a link above and choose Add download.",
        };
        let grouping = self.grouping;
        self.refresh_entries(cx);
        let nothing = self.entries.is_empty();
        let selected_job = self.selected_job(cx);
        let can_move = selected_job.as_ref().is_some_and(|j| !j.state.is_finished());
        let none_selected = selected_job.is_none();
        let list_name = match self.filter {
            JobFilter::All => "Jobs in the queue",
            JobFilter::Downloads => "Downloads",
        };
        let list_id = match self.filter {
            JobFilter::All => "job-list",
            JobFilter::Downloads => "download-list",
        };
        let theme = cx.theme();
        crate::ui::region(list_id)
            .v_flex()
            .key_context(keys::JOB_LIST)
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &keys::JobNext, _, cx| this.step(Step::Next, cx)))
            .on_action(cx.listener(|this, _: &keys::JobPrevious, _, cx| this.step(Step::Previous, cx)))
            .on_action(cx.listener(|this, _: &keys::JobFirst, _, cx| this.step(Step::First, cx)))
            .on_action(cx.listener(|this, _: &keys::JobLast, _, cx| this.step(Step::Last, cx)))
            .on_action(cx.listener(|this, _: &keys::JobMain, window, cx| this.main_action(window, cx)))
            .on_action(cx.listener(|this, _: &keys::JobPauseResume, window, cx| {
                this.run_on_selected(
                    |c| matches!(c, JobCommand::Pause(_) | JobCommand::Resume(_)),
                    "paused or resumed",
                    window,
                    cx,
                )
            }))
            .on_action(cx.listener(|this, _: &keys::JobCancel, window, cx| {
                this.run_on_selected(|c| matches!(c, JobCommand::Cancel(_)), "cancelled", window, cx)
            }))
            .on_action(cx.listener(|this, _: &keys::JobRetry, window, cx| {
                this.run_on_selected(|c| matches!(c, JobCommand::Retry(_)), "tried again", window, cx)
            }))
            .on_action(cx.listener(|this, _: &keys::JobRemove, window, cx| {
                this.run_on_selected(
                    |c| matches!(c, JobCommand::Remove(_)),
                    "removed from the list. Cancel it first (C)",
                    window,
                    cx,
                )
            }))
            .on_action(cx.listener(|this, _: &keys::JobFailedItems, _, cx| {
                if let Some(job) = this.selected_job(cx).filter(|j| j.failed_items > 0) {
                    this.toggle_failed(job.id, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &keys::JobDetails, window, cx| {
                if let Some(job) = this.selected_job(cx) {
                    this.show_details(job.id, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &keys::JobOpenFolder, _, cx| {
                if let Some(job) =
                    this.selected_job(cx).filter(|j| j.kind == JobKind::Download && j.state == JobState::Done)
                {
                    this.open_result(job.id, true, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &keys::ClearFinished, _, cx| this.clear_finished(cx)))
            .on_action(cx.listener(|this, _: &keys::JobMoveUp, window, cx| this.move_selected(true, window, cx)))
            .on_action(cx.listener(|this, _: &keys::JobMoveDown, window, cx| this.move_selected(false, window, cx)))
            .on_action(cx.listener(|this, _: &keys::JobLimit, window, cx| this.limit_selected(window, cx)))
            .on_action(cx.listener(|_, _: &keys::GlobalLimits, window, cx| inspect::open_global_limits(window, cx)))
            .on_action(cx.listener(|this, _: &keys::JobInspect, window, cx| this.inspect_selected(window, cx)))
            .on_action(cx.listener(|this, _: &keys::GroupDownloads, _, cx| {
                if this.filter == JobFilter::Downloads {
                    this.set_grouping(this.grouping.next(), cx);
                }
            }))
            // UI-17: the list shows when it has the keyboard.
            .border_2()
            .border_color(if has_keyboard { theme.ring } else { theme.ring.alpha(0.) })
            .size_full()
            .min_h_0()
            .child(
                h_flex()
                    .flex_wrap()
                    .px_3()
                    .py_2()
                    .gap_2()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        crate::ui::text("queue-summary", summary)
                            .flex_1()
                            .min_w(px(160.))
                            .text_sm()
                            .text_color(theme.muted_foreground),
                    )
                    .when(self.filter == JobFilter::Downloads, |this| {
                        this.child(
                            Button::new("download-grouping")
                                .small()
                                .label(format!("Groups: {}", grouping.label()))
                                .accessibility_label(format!(
                                    "Groups of the downloads: {}. Press for {}.",
                                    grouping.label(),
                                    grouping.next().label()
                                ))
                                .tooltip("One list, by type, or by status (G)")
                                .on_click(cx.listener(|this, _, _, cx| this.set_grouping(this.grouping.next(), cx))),
                        )
                    })
                    .child(
                        Button::new("job-move-up")
                            .small()
                            .icon(IconName::ArrowUp)
                            .accessibility_label("Move the selected job earlier in the queue")
                            .tooltip("Move the selected job earlier in the queue (Alt+Up)")
                            .disabled(!can_move)
                            .on_click(cx.listener(|this, _, window, cx| this.move_selected(true, window, cx))),
                    )
                    .child(
                        Button::new("job-move-down")
                            .small()
                            .icon(IconName::ArrowDown)
                            .accessibility_label("Move the selected job later in the queue")
                            .tooltip("Move the selected job later in the queue (Alt+Down)")
                            .disabled(!can_move)
                            .on_click(cx.listener(|this, _, window, cx| this.move_selected(false, window, cx))),
                    )
                    .child(
                        Button::new("job-limit")
                            .small()
                            .label("Job limit…")
                            .tooltip("Set the speed limit of the selected job (L)")
                            .disabled(!can_move)
                            .on_click(cx.listener(|this, _, window, cx| this.limit_selected(window, cx))),
                    )
                    .child(
                        Button::new("job-inspect")
                            .small()
                            .label("Transfer details")
                            .tooltip("Files, connections, speed and checks of the selected job (I)")
                            .disabled(none_selected)
                            .on_click(cx.listener(|this, _, window, cx| this.inspect_selected(window, cx))),
                    )
                    .child(
                        Button::new("global-limits")
                            .small()
                            .label("Speed limits…")
                            .tooltip("Set the speed limits for everything (Shift+L)")
                            .on_click(|_, window, cx| inspect::open_global_limits(window, cx)),
                    )
                    .child(
                        Button::new(match self.filter {
                            JobFilter::All => "clear-finished",
                            JobFilter::Downloads => "clear-finished-downloads",
                        })
                        .small()
                        .label("Clear finished")
                        .disabled(finished == 0)
                        .on_click(cx.listener(|this, _, _, cx| this.clear_finished(cx))),
                    ),
            )
            .child(if nothing {
                div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .p_6()
                    .text_color(theme.muted_foreground)
                    .child(empty_text)
                    .into_any_element()
            } else {
                div()
                    .flex_1()
                    .min_h_0()
                    .child(
                        crate::ui::region(match self.filter {
                            JobFilter::All => "job-rows",
                            JobFilter::Downloads => "download-rows",
                        })
                        .role(Role::List)
                        .aria_label(list_name)
                        .relative()
                        .size_full()
                        .child(
                            list(self.list.clone(), cx.processor(|this, ix: usize, _, cx| this.render_entry(ix, cx)))
                                .size_full(),
                        )
                        .child(div().absolute().inset_0().child(Scrollbar::vertical(&self.list))),
                    )
                    .into_any_element()
            })
            // On the list itself, so that Shift+F10 opens it for the selected job.
            .context_menu(move |menu, _, _| job_menu(menu, selected_job.as_ref()))
    }
}

/// Completion and problem messages for the window (UI-18 in-app part).
pub fn notify_finished(job: &JobView, window: &mut Window, cx: &mut App) {
    use gpui_kit::component::notification::Notification;
    let name = if job.label.is_empty() { kind_label(job.kind).to_string() } else { job.label.clone() };
    let note = match job.state {
        JobState::Done => Notification::success(format!("Finished: {name}")),
        JobState::PartlyFailed => Notification::warning(format!(
            "{name} finished, but {} could not be completed. Open the Queue to see why and retry.",
            crate::format::items(job.failed_items as usize)
        )),
        JobState::Failed => Notification::error(format!(
            "{name} failed: {}",
            job.error.clone().unwrap_or_else(|| "open the Queue for details".into())
        )),
        _ => return,
    };
    window.push_notification(note, cx);
}

#[cfg(test)]
mod tests {
    use super::*;
    use ls_engine::{JobSpec, Location, Op, QuestionKind};
    use ls_vfs::VPath;

    #[test]
    fn the_arrow_keys_step_through_the_jobs_as_drawn() {
        let ids = [30, 20, 10];
        assert_eq!(step_selection(&ids, None, Step::Next), Some(30), "Down with nothing selected starts at the top");
        assert_eq!(step_selection(&ids, None, Step::Previous), Some(10));
        assert_eq!(step_selection(&ids, Some(30), Step::Next), Some(20));
        assert_eq!(step_selection(&ids, Some(10), Step::Next), Some(10), "it stops at the end");
        assert_eq!(step_selection(&ids, Some(30), Step::Previous), Some(30));
        assert_eq!(step_selection(&ids, Some(20), Step::First), Some(30));
        assert_eq!(step_selection(&ids, Some(20), Step::Last), Some(10));
        // The selected job was removed: start again from the top.
        assert_eq!(step_selection(&ids, Some(99), Step::Next), Some(30));
        assert_eq!(step_selection(&[], Some(1), Step::Next), None);
    }

    #[test]
    fn a_failed_job_says_what_is_kept_and_what_to_do() {
        assert_eq!(
            job_problem(JobState::Failed, "the server closed the connection."),
            "the server closed the connection. Files that finished are kept. “Retry” continues with what is left; “Show details” has the full report."
        );
        assert_eq!(
            job_problem(JobState::NeedsAttention, "the link expired"),
            "the link expired. Nothing more happens until you answer."
        );
        assert_eq!(job_problem(JobState::Cancelled, "stopped"), "stopped.");
    }

    #[test]
    fn details_hold_the_error_the_failed_items_and_the_log_lines() {
        let mut failed = job(7, JobKind::Copy, JobState::PartlyFailed);
        failed.error = Some("1 of 2 items failed".into());
        let (title, intro, lines) = job_details(&failed, &[], &[]);
        assert_eq!(title, "Details of “job 7”");
        assert!(intro.starts_with("What the transfer code reported"), "{intro}");
        assert_eq!(lines, ["job 7: Copy, partly-failed", "error: 1 of 2 items failed"]);

        let line = crate::log::Line {
            at_ms: 0,
            level: crate::log::Level::Error,
            source: "transfer".into(),
            text: "reel.mov: disk full".into(),
            job: Some(7),
        };
        let (_, _, lines) = job_details(&failed, &[], std::slice::from_ref(&line));
        assert_eq!(lines.len(), 3);
        assert!(
            lines[2].contains("error") && lines[2].ends_with("transfer job 7: reel.mov: disk full"),
            "{}",
            lines[2]
        );

        let fine = job(8, JobKind::Copy, JobState::Done);
        let (_, intro, lines) = job_details(&fine, &[], &[]);
        assert_eq!(lines.len(), 1);
        assert_eq!(intro, "Nothing more was recorded for this job in this session.");
    }

    fn job(id: JobId, kind: JobKind, state: JobState) -> JobView {
        JobView {
            rolling_back: false,
            link_expired: false,
            queue_position: None,
            id,
            kind,
            label: format!("job {id}"),
            state,
            created_ms: 2_000,
            finished_ms: None,
            error: None,
            total_items: 2,
            done_items: 0,
            failed_items: 0,
            skipped_items: 0,
            total_bytes: 100,
            done_bytes: 0,
            scan_done: true,
            move_method: None,
            rate_bps: 0.0,
            spec: JobSpec::delete(vec![Location::local(VPath::root())]),
        }
    }

    fn question(id: u64, job_id: JobId) -> Question {
        Question {
            id,
            job_id,
            item_id: None,
            kind: QuestionKind::Confirm { title: "t".into(), detail: "d".into() },
            choices: vec![],
            can_apply_to_all: false,
        }
    }

    #[test]
    fn a_download_from_outside_is_announced_once_and_our_own_are_not() {
        let arrived = |s: &mut QueueState, id, kind| {
            matches!(
                s.apply(Event::Job(Box::new(job(id, kind, JobState::Queued)))),
                Some(QueueEvent::DownloadArrived(_))
            )
        };
        let mut s = QueueState::started_at(1_000);
        // A download from before this window started was already there: by event or by list.
        let mut old = job(1, JobKind::Download, JobState::Running);
        old.created_ms = 999;
        assert_eq!(s.apply(Event::Job(Box::new(old.clone()))), None);
        assert!(s.set_jobs(vec![old.clone()], s.clock()).is_empty());
        let mut older = job(9, JobKind::Download, JobState::Paused);
        older.created_ms = 5;
        assert!(s.set_jobs(vec![old.clone(), older], s.clock()).is_empty());
        assert!(!arrived(&mut s, 1, JobKind::Download), "a known job is not new");
        assert!(!arrived(&mut s, 2, JobKind::Copy), "only downloads are announced");
        assert!(arrived(&mut s, 3, JobKind::Download));
        assert!(!arrived(&mut s, 3, JobKind::Download), "once");
        // One this window asked for.
        s.expect_own_download();
        assert!(!arrived(&mut s, 4, JobKind::Download));
        assert!(arrived(&mut s, 5, JobKind::Download));
        // One this window asked for that was refused never shows up, and does not hide the next.
        s.expect_own_download();
        s.own_download_failed();
        assert!(arrived(&mut s, 6, JobKind::Download));

        // The race at the start of the app: the download is handed over while the first
        // list is being read. Whichever comes first, it is announced, and once.
        let mut by_event = QueueState::started_at(1_000);
        let asked = by_event.clock();
        assert!(arrived(&mut by_event, 7, JobKind::Download), "the event comes before the first list");
        assert!(by_event.set_jobs(vec![job(7, JobKind::Download, JobState::Queued)], asked).is_empty());
        assert!(by_event.job(7).is_some());
        let mut by_list = QueueState::started_at(1_000);
        let listed = by_list.set_jobs(vec![job(8, JobKind::Download, JobState::Queued)], by_list.clock());
        assert!(matches!(listed.as_slice(), [QueueEvent::DownloadArrived(j)] if j.id == 8), "the list comes first");
        assert!(!arrived(&mut by_list, 8, JobKind::Download), "its event is not a second announcement");
    }

    #[test]
    fn a_job_that_is_rolling_back_says_so_and_offers_nothing_to_press() {
        let mut j = job(1, JobKind::Move, JobState::Running);
        assert_eq!(job_state_text(&j), state_label(JobState::Running));
        assert!(!commands_for(&j).is_empty());
        j.rolling_back = true;
        assert_eq!(job_state_text(&j), "Rolling back");
        assert_eq!(commands_for(&j), vec![], "no Pause, no Resume, no Cancel: it goes on by itself");
        // Once it has ended the usual commands are back.
        j.rolling_back = false;
        j.state = JobState::Failed;
        assert_eq!(job_state_text(&j), state_label(JobState::Failed));
        assert!(!commands_for(&j).is_empty());
    }

    #[test]
    fn jobs_whose_first_events_come_in_another_order_are_drawn_in_queue_order() {
        let mut s = QueueState::default();
        for id in [2, 3, 1] {
            s.apply(Event::Job(Box::new(job(id, JobKind::Copy, JobState::Queued))));
        }
        assert_eq!(s.movable(), [1, 2, 3]);
        // A place the user chose stays, and a new job still goes last.
        s.move_before(3, Some(1));
        s.apply(Event::Job(Box::new(job(4, JobKind::Copy, JobState::Queued))));
        assert_eq!(s.movable(), [3, 1, 2, 4]);
    }

    #[test]
    fn a_list_that_is_older_than_the_events_does_not_undo_them() {
        let mut s = QueueState::default();
        s.set_jobs(vec![job(1, JobKind::Copy, JobState::Queued), job(2, JobKind::Copy, JobState::Queued)], 0);
        // A list is asked for; while it is on its way three things happen.
        let asked = s.clock();
        s.apply(Event::Job(Box::new(job(1, JobKind::Copy, JobState::Running))));
        s.apply(Event::JobRemoved { id: 2 });
        s.apply(Event::Job(Box::new(job(3, JobKind::Copy, JobState::Queued))));
        // The list still has the old picture.
        s.set_jobs(vec![job(1, JobKind::Copy, JobState::Queued), job(2, JobKind::Copy, JobState::Queued)], asked);
        assert_eq!(s.job(1).map(|j| j.state), Some(JobState::Running), "the event is newer than the list");
        assert!(s.job(2).is_none(), "a removed job does not come back");
        assert!(s.job(3).is_some(), "a job the list does not know yet stays");
        assert_eq!(s.jobs().map(|j| j.id).collect::<Vec<_>>(), [1, 3]);
        // A list asked for afterwards is the truth again.
        s.set_jobs(vec![job(3, JobKind::Copy, JobState::Paused)], s.clock());
        assert_eq!(s.jobs().map(|j| (j.id, j.state)).collect::<Vec<_>>(), [(3, JobState::Paused)]);
    }

    #[test]
    fn job_updates_replace_and_finishing_is_reported_once() {
        let mut s = QueueState::default();
        assert_eq!(s.apply(Event::Job(Box::new(job(1, JobKind::Copy, JobState::Queued)))), None);
        let mut running = job(1, JobKind::Copy, JobState::Running);
        running.rate_bps = 2048.0;
        running.done_bytes = 50;
        assert_eq!(s.apply(Event::Job(Box::new(running))), None);
        assert_eq!(s.active_count(), 1);
        assert_eq!(s.total_rate(), 2048.0);
        assert_eq!(s.job(1).unwrap().done_bytes, 50);

        let done = job(1, JobKind::Copy, JobState::Done);
        assert!(matches!(s.apply(Event::Job(Box::new(done.clone()))), Some(QueueEvent::JobFinished(j)) if j.id == 1));
        // The same finished state again (for example after a reorder) is not news.
        assert_eq!(s.apply(Event::Job(Box::new(done))), None);
        assert_eq!(s.active_count(), 0);
        assert_eq!(s.total_rate(), 0.0);

        // A job first seen already finished still counts as finishing.
        assert!(s.apply(Event::Job(Box::new(job(2, JobKind::Copy, JobState::Failed)))).is_some());
        assert_eq!(s.jobs().map(|j| j.id).collect::<Vec<_>>(), [2, 1], "newest first");

        s.apply(Event::JobRemoved { id: 1 });
        assert!(s.job(1).is_none());
    }

    #[test]
    fn questions_open_once_and_close() {
        let mut s = QueueState::default();
        s.apply(Event::Job(Box::new(job(1, JobKind::Copy, JobState::NeedsAttention))));
        assert!(matches!(s.apply(Event::Question(Box::new(question(9, 1)))), Some(QueueEvent::QuestionOpened(_))));
        assert_eq!(s.apply(Event::Question(Box::new(question(9, 1)))), None);
        assert!(s.set_questions(vec![question(9, 1)]).is_empty());
        assert_eq!(s.question_for(1).map(|q| q.id), Some(9));
        assert_eq!(s.attention_count(), 1, "a job with a question counts once");
        // A question can arrive before the job's own state does.
        s.apply(Event::Question(Box::new(question(10, 2))));
        assert_eq!(s.attention_count(), 2);
        s.apply(Event::QuestionClosed { id: 10 });
        assert_eq!(s.apply(Event::QuestionClosed { id: 9 }), Some(QueueEvent::QuestionClosed(9)));
        assert_eq!(s.apply(Event::QuestionClosed { id: 9 }), None);
        assert!(s.questions().is_empty());
    }

    #[test]
    fn expired_downloads_ask_for_a_new_link() {
        let mut s = QueueState::default();
        let waiting = job(4, JobKind::Download, JobState::NeedsAttention);
        s.apply(Event::Job(Box::new(waiting.clone())));
        assert!(!s.needs_new_link(&waiting), "not known to be expired yet");
        s.apply(Event::Item(Box::new(ItemView {
            id: 1,
            job_id: 4,
            op: Op::Transfer,
            phase: 0,
            src: None,
            dst: None,
            size: 0,
            state: ItemState::LinkExpired,
            bytes_done: 0,
            error: None,
            outcome: None,
            move_step: None,
        })));
        assert!(s.needs_new_link(&waiting));
        // The engine's own message is enough too (after a restart no item event is replayed).
        let mut restarted = QueueState::default();
        let mut j = job(5, JobKind::Download, JobState::NeedsAttention);
        j.error = Some("The download link has expired. Supply a new link to continue.".into());
        restarted.set_jobs(vec![j.clone()], 0);
        assert!(restarted.needs_new_link(&j));
        // Once it runs again the flag is gone.
        let running = job(4, JobKind::Download, JobState::Running);
        s.apply(Event::Job(Box::new(running.clone())));
        assert!(!s.needs_new_link(&running));
    }

    #[test]
    fn pause_all_and_resume_all_pick_the_jobs_that_allow_it() {
        let jobs = [
            job(1, JobKind::Copy, JobState::Running),
            job(2, JobKind::Download, JobState::Queued),
            job(3, JobKind::Copy, JobState::Paused),
            job(4, JobKind::Copy, JobState::Done),
            job(5, JobKind::Copy, JobState::NeedsAttention),
            job(6, JobKind::Copy, JobState::Scanning),
            job(7, JobKind::Copy, JobState::Failed),
        ];
        let pause = all_of(jobs.iter(), |c| matches!(c, JobCommand::Pause(_)));
        assert_eq!(pause, [JobCommand::Pause(1), JobCommand::Pause(2), JobCommand::Pause(6)]);
        let resume = all_of(jobs.iter(), |c| matches!(c, JobCommand::Resume(_)));
        assert_eq!(resume, [JobCommand::Resume(3)]);
        assert_eq!(all_of([].iter(), |c| matches!(c, JobCommand::Pause(_))), []);
    }

    #[test]
    fn buttons_follow_the_state() {
        let labels = |state| commands_for(&job(1, JobKind::Copy, state)).into_iter().map(|c| c.0).collect::<Vec<_>>();
        assert_eq!(labels(JobState::Running), ["Pause", "Cancel"]);
        assert_eq!(labels(JobState::Paused), ["Resume", "Cancel"]);
        assert_eq!(labels(JobState::PartlyFailed), ["Retry", "Remove"]);
        assert_eq!(labels(JobState::Done), ["Remove"]);
        assert!(JobFilter::Downloads.accepts(&job(1, JobKind::Download, JobState::Done)));
        assert!(!JobFilter::Downloads.accepts(&job(1, JobKind::Copy, JobState::Done)));
    }

    #[test]
    fn shell_paths_lose_the_long_path_prefix() {
        assert_eq!(plain_os_path(r"\\?\C:\Users\a\b.zip".into()), std::path::PathBuf::from(r"C:\Users\a\b.zip"));
        assert_eq!(plain_os_path("/home/a/b.zip".into()), std::path::PathBuf::from("/home/a/b.zip"));
    }
}
