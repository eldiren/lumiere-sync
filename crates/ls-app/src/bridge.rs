//! The seam between the Tokio back end and the GPUI front end.
//!
//! One multi-thread Tokio runtime, owned by [`Core`], runs every back-end
//! future. Results come back to the UI thread through channels and join
//! handles awaited from GPUI tasks, so the UI thread never waits on the network.

use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::{App, AppContext as _, Context, Entity, Global};
use ls_config::{Appearance, Bookmarks, Paths, Remotes, SecretStore, Settings, open_secret_store};
use ls_engine::{Engine, Event, Journal};
use ls_ipc::{Command, Host, Reply, Session};
use ls_remotes::{ConfigResolver, Prompter, engine_settings};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

/// How often the UI is told about engine activity, at most.
pub const UI_INTERVAL: Duration = Duration::from_millis(100);
/// How long a connection waits for the person to answer a prompt before giving up.
const PROMPT_TIMEOUT: Duration = Duration::from_secs(300);

/// Requests from other processes (ARCH-5) that only a window can carry out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostEvent {
    Show,
    SettingsChanged,
}

struct GuiHost {
    tx: UnboundedSender<HostEvent>,
}

impl Host for GuiHost {
    fn is_gui(&self) -> bool {
        true
    }
    fn show(&self) {
        let _ = self.tx.send(HostEvent::Show);
    }
    fn settings_changed(&self) {
        let _ = self.tx.send(HostEvent::SettingsChanged);
    }
}

/// A question a connection needs answered. The asking Tokio thread blocks on
/// `reply`; the UI thread shows a dialog and sends the answer.
pub enum PromptRequest {
    TrustHost { host: String, key_type: String, fingerprint: String, reply: std::sync::mpsc::Sender<bool> },
    Ask { prompt: String, echo: bool, reply: std::sync::mpsc::Sender<Option<String>> },
}

struct UiPrompter {
    tx: UnboundedSender<PromptRequest>,
}

impl Prompter for UiPrompter {
    fn trust_host(&self, host: &str, key_type: &str, fingerprint: &str) -> bool {
        let (reply, answer) = std::sync::mpsc::channel();
        let request = PromptRequest::TrustHost {
            host: host.to_string(),
            key_type: key_type.to_string(),
            fingerprint: fingerprint.to_string(),
            reply,
        };
        if self.tx.send(request).is_err() {
            return false;
        }
        answer.recv_timeout(PROMPT_TIMEOUT).unwrap_or(false)
    }
    fn ask(&self, prompt: &str, echo: bool) -> Option<String> {
        let (reply, answer) = std::sync::mpsc::channel();
        if self.tx.send(PromptRequest::Ask { prompt: prompt.to_string(), echo, reply }).is_err() {
            return None;
        }
        answer.recv_timeout(PROMPT_TIMEOUT).ok().flatten()
    }
}

/// Used when no credential store can be opened: every access explains why.
struct NoSecrets(String);

impl SecretStore for NoSecrets {
    fn get(&self, _: &str) -> ls_config::Result<Option<String>> {
        Err(ls_config::ConfigError::Secret(self.0.clone()))
    }
    fn set(&self, _: &str, _: &str) -> ls_config::Result<()> {
        Err(ls_config::ConfigError::Secret(self.0.clone()))
    }
    fn delete(&self, _: &str) -> ls_config::Result<()> {
        Err(ls_config::ConfigError::Secret(self.0.clone()))
    }
    fn describe(&self) -> String {
        "not available".into()
    }
}

/// Receiving ends the window takes over once it exists.
pub struct Channels {
    pub host: UnboundedReceiver<HostEvent>,
    pub prompts: UnboundedReceiver<PromptRequest>,
    /// Engine events, already grouped to at most one batch per [`UI_INTERVAL`].
    pub events: UnboundedReceiver<Vec<Event>>,
}

/// Everything the pages need from the back end. Stored as a GPUI global.
#[derive(Clone)]
pub struct Core {
    pub rt: Arc<tokio::runtime::Runtime>,
    pub paths: Paths,
    pub session: Arc<Session>,
    pub engine: Engine,
    pub secrets: Arc<dyn SecretStore>,
    /// Why credentials cannot be stored, when they cannot.
    pub secrets_error: Option<String>,
    pub prompter: Arc<dyn Prompter>,
}

impl Global for Core {}

pub enum Started {
    Owner(Box<Core>, Channels),
    /// Another process owns the journal; `gui` says whether it has a window.
    AlreadyRunning {
        gui: bool,
        pid: u32,
    },
}

fn now_slot() -> (u8, u16) {
    use chrono::{Datelike, Timelike};
    let n = chrono::Local::now();
    (n.weekday().num_days_from_monday() as u8, (n.hour() * 60 + n.minute()) as u16)
}

impl Core {
    /// Become the single instance for `paths`, or find out who already is.
    /// With `show_existing`, a running window is asked to come to the front.
    pub fn start(paths: Paths, show_existing: bool) -> Result<Started, String> {
        let rt = Arc::new(
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .thread_name("lumiere-backend")
                .build()
                .map_err(|e| format!("cannot start the background workers: {e}"))?,
        );
        let (host_tx, host_rx) = unbounded_channel();
        let (prompt_tx, prompt_rx) = unbounded_channel();
        let (secrets, secrets_error): (Arc<dyn SecretStore>, Option<String>) = match open_secret_store(&paths, None) {
            Ok(s) => (s, None),
            Err(e) => {
                let why = e.to_string();
                (Arc::new(NoSecrets(why.clone())), Some(why))
            }
        };
        let prompter: Arc<dyn Prompter> = Arc::new(UiPrompter { tx: prompt_tx });
        let resolver = Arc::new(ConfigResolver::new(paths.clone(), secrets.clone(), prompter.clone()));
        let session = rt.block_on(async {
            let p = paths.clone();
            Session::open(&paths, Arc::new(GuiHost { tx: host_tx }), move || {
                let settings = Settings::load(&p).unwrap_or_default();
                let remotes = Remotes::load(&p).unwrap_or_default();
                Engine::open(
                    Journal::open(&p.journal_file())?,
                    resolver,
                    engine_settings(&settings, &remotes, now_slot()),
                )
            })
            .await
        });
        let session = session.map_err(|e| e.to_string())?;
        let Some(engine) = session.engine().cloned() else {
            let (gui, pid) = rt.block_on(async {
                let who = match session.call(Command::Ping).await {
                    Ok(Reply::Pong { gui, pid, .. }) => (gui, pid),
                    _ => (false, 0),
                };
                if who.0 && show_existing {
                    let _ = session.call(Command::Show).await;
                }
                who
            });
            return Ok(Started::AlreadyRunning { gui, pid });
        };
        let (batch_tx, batch_rx) = unbounded_channel();
        let events = rt.block_on(session.subscribe()).map_err(|e| e.to_string())?;
        rt.spawn(batch_events(events, batch_tx, UI_INTERVAL));
        // XFER-21: the bandwidth schedule changes with the clock.
        rt.spawn(follow_schedule(engine.clone(), paths.clone()));
        let core = Core { rt, paths, session: Arc::new(session), engine, secrets, secrets_error, prompter };
        Ok(Started::Owner(Box::new(core), Channels { host: host_rx, prompts: prompt_rx, events: batch_rx }))
    }

    pub fn get(cx: &App) -> &Core {
        cx.global::<Core>()
    }

    /// Run a back-end future on the Tokio runtime. Await the handle from a GPUI task.
    pub fn spawn<T: Send + 'static>(
        &self,
        fut: impl Future<Output = T> + Send + 'static,
    ) -> tokio::task::JoinHandle<T> {
        self.rt.spawn(fut)
    }

    /// Run a back-end future that cannot be handed from thread to thread (the
    /// compiler cannot prove it for the sync engine's futures). It gets a worker
    /// thread of its own for as long as it runs; `make` builds it there.
    pub fn spawn_pinned<T, F>(&self, make: impl FnOnce() -> F + Send + 'static) -> tokio::task::JoinHandle<T>
    where
        T: Send + 'static,
        F: Future<Output = T>,
    {
        let handle = self.rt.handle().clone();
        self.rt.spawn_blocking(move || handle.block_on(make()))
    }

    /// Make the engine use what is in the configuration files right now.
    pub fn apply_to_engine(&self, settings: &Settings, remotes: &Remotes) {
        self.engine.set_settings(engine_settings(settings, remotes, now_slot()));
    }

    /// Stop transfers so the next start can continue them.
    pub fn shutdown(&self) -> tokio::task::JoinHandle<()> {
        let engine = self.engine.clone();
        self.rt.spawn(async move { engine.shutdown().await })
    }
}

async fn follow_schedule(engine: Engine, paths: Paths) {
    loop {
        tokio::time::sleep(Duration::from_secs(60)).await;
        let Ok(settings) = Settings::load(&paths) else { continue };
        if settings.transfers.schedule.is_empty() {
            continue;
        }
        let remotes = Remotes::load(&paths).unwrap_or_default();
        let next = engine_settings(&settings, &remotes, now_slot());
        if next != engine.settings() {
            engine.set_settings(next);
        }
    }
}

/// Keep only what the UI can still use from a burst of events: the newest
/// state of each job and the newest progress of each item. Everything else
/// (questions, removals, item results) is kept in order.
pub fn coalesce(events: Vec<Event>) -> Vec<Event> {
    use std::collections::HashSet;
    let mut jobs = HashSet::new();
    let mut items = HashSet::new();
    let mut out: Vec<Event> = Vec::with_capacity(events.len());
    for e in events.into_iter().rev() {
        let keep = match &e {
            Event::Job(j) => jobs.insert(j.id),
            Event::Progress { item_id, .. } => items.insert(*item_id),
            _ => true,
        };
        if keep {
            out.push(e);
        }
    }
    out.reverse();
    out
}

/// Forward events in batches, at most one batch per `interval` (≤ 10 per second for the UI).
pub async fn batch_events(mut rx: UnboundedReceiver<Event>, tx: UnboundedSender<Vec<Event>>, interval: Duration) {
    while let Some(first) = rx.recv().await {
        let mut batch = vec![first];
        let deadline = tokio::time::Instant::now() + interval;
        loop {
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Ok(Some(e)) => batch.push(e),
                Ok(None) => {
                    let _ = tx.send(coalesce(batch));
                    return;
                }
                Err(_) => break,
            }
        }
        if tx.send(coalesce(batch)).is_err() {
            return;
        }
    }
}

/// UI-19: Light and Dark override the operating system; System follows it.
pub fn theme_mode(appearance: Appearance, system: ThemeMode) -> ThemeMode {
    match appearance {
        Appearance::System => system,
        Appearance::Light => ThemeMode::Light,
        Appearance::Dark => ThemeMode::Dark,
    }
}

/// The saved configuration as the pages see it. One entity, observed by every page.
pub struct AppState {
    pub settings: Settings,
    pub remotes: Remotes,
    pub bookmarks: Bookmarks,
    /// What the operating system currently asks for.
    pub system_mode: ThemeMode,
    /// UI-20: false when the system's light or dark setting could not be read (some Linux desktops).
    pub system_mode_known: bool,
    /// UI-21: the operating system's high-contrast mode, where it can be asked.
    pub os_high_contrast: Option<bool>,
    /// What the theme was last built from.
    applied_theme: Option<(ThemeMode, bool)>,
    /// The last problem reading or writing configuration, in plain words.
    pub error: Option<String>,
}

/// Handle to the shared [`AppState`].
#[derive(Clone)]
pub struct Shared(pub Entity<AppState>);

impl Global for Shared {}

impl Shared {
    pub fn get(cx: &App) -> Entity<AppState> {
        cx.global::<Shared>().0.clone()
    }
}

impl AppState {
    pub fn load(paths: &Paths, system_mode: ThemeMode) -> Self {
        let mut error = None;
        let mut settings = Settings::load(paths).unwrap_or_else(|e| {
            error = Some(e.to_string());
            Settings::default()
        });
        if error.is_none() {
            // UI-21: the switch used to live in a file of its own; it is a setting now.
            crate::theme::move_old_high_contrast(paths, &mut settings);
        }
        let remotes = Remotes::load(paths).unwrap_or_else(|e| {
            error = Some(e.to_string());
            Remotes::default()
        });
        let bookmarks = Bookmarks::load(paths).unwrap_or_else(|e| {
            error = Some(e.to_string());
            Bookmarks::default()
        });
        Self {
            settings,
            remotes,
            bookmarks,
            system_mode,
            system_mode_known: true,
            os_high_contrast: None,
            applied_theme: None,
            error,
        }
    }

    /// Install the shared state and apply the saved appearance.
    pub fn install(cx: &mut App) -> Entity<AppState> {
        let paths = Core::get(cx).paths.clone();
        let system_mode = ThemeMode::from(cx.window_appearance());
        let state = cx.new(|_| AppState::load(&paths, system_mode));
        cx.set_global(Shared(state.clone()));
        state.update(cx, |s, cx| s.apply_appearance(cx));
        state
    }

    /// Ask the operating system what the toolkit does not tell: high contrast
    /// (Windows), and on Linux whether light or dark can be read at all (UI-20).
    /// Called by the real app, not by tests.
    pub fn ask_the_system(&mut self, cx: &mut Context<Self>) {
        self.os_high_contrast = crate::theme::os_high_contrast();
        if let Some(read) = crate::theme::system_appearance_override() {
            self.system_mode_known = read.is_some();
            // UI-20: what cannot be read is Light.
            self.system_mode = read.unwrap_or(ThemeMode::Light);
        }
        self.apply_appearance(cx);
        cx.notify();
    }

    /// High contrast is on when the person switched it on here or in the operating system.
    pub fn high_contrast_on(&self) -> bool {
        self.settings.ui.high_contrast || self.os_high_contrast == Some(true)
    }

    /// UI-21: the app's own switch, the setting `ui.high_contrast`.
    pub fn set_high_contrast(&mut self, on: bool, cx: &mut Context<Self>) -> Result<(), String> {
        self.update_settings(cx, |s| s.ui.high_contrast = on)
    }

    pub fn mode(&self) -> ThemeMode {
        theme_mode(self.settings.ui.appearance, self.system_mode)
    }

    pub fn apply_appearance(&mut self, cx: &mut App) {
        let wanted = (self.mode(), self.high_contrast_on());
        if self.applied_theme != Some(wanted) || cx.global::<Theme>().mode != wanted.0 {
            self.applied_theme = Some(wanted);
            crate::theme::apply(wanted.0, wanted.1, cx);
        }
    }

    /// The operating system switched between light and dark (UI-19).
    pub fn set_system_mode(&mut self, mode: ThemeMode, cx: &mut Context<Self>) {
        // The system's high-contrast mode changes the appearance too; ask again.
        if self.os_high_contrast.is_some() {
            self.os_high_contrast = crate::theme::os_high_contrast();
            self.apply_appearance(cx);
        }
        if !self.system_mode_known {
            return;
        }
        if self.system_mode != mode {
            self.system_mode = mode;
            self.apply_appearance(cx);
            cx.notify();
        }
    }

    /// Read both files again (another process changed them, UI-22) and apply them.
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        let core = Core::get(cx).clone();
        let system_mode = self.system_mode;
        let (known, os_high, applied) = (self.system_mode_known, self.os_high_contrast, self.applied_theme);
        *self = AppState::load(&core.paths, system_mode);
        self.system_mode_known = known;
        self.os_high_contrast = os_high;
        self.applied_theme = applied;
        core.apply_to_engine(&self.settings, &self.remotes);
        self.apply_appearance(cx);
        cx.notify();
    }

    /// Change settings, save them, and make them take effect without a restart.
    pub fn update_settings(&mut self, cx: &mut Context<Self>, edit: impl FnOnce(&mut Settings)) -> Result<(), String> {
        let core = Core::get(cx).clone();
        let mut next = self.settings.clone();
        edit(&mut next);
        next.clamp();
        next.save(&core.paths).map_err(|e| e.to_string())?;
        self.settings = next;
        core.apply_to_engine(&self.settings, &self.remotes);
        self.apply_appearance(cx);
        cx.notify();
        Ok(())
    }

    /// Replace the saved remotes and tell the engine about connection limits.
    pub fn save_remotes(&mut self, remotes: Remotes, cx: &mut Context<Self>) -> Result<(), String> {
        let core = Core::get(cx).clone();
        remotes.save(&core.paths).map_err(|e| e.to_string())?;
        self.remotes = remotes;
        core.apply_to_engine(&self.settings, &self.remotes);
        cx.notify();
        Ok(())
    }

    /// Change the bookmarks and save them. The file is read first, so one that
    /// cannot be read is reported and never written over.
    pub fn edit_bookmarks(
        &mut self,
        cx: &mut Context<Self>,
        edit: impl FnOnce(&mut Bookmarks) -> ls_config::Result<()>,
    ) -> Result<(), String> {
        let paths = Core::get(cx).paths.clone();
        let mut next = Bookmarks::load(&paths).map_err(|e| e.to_string())?;
        edit(&mut next).map_err(|e| e.to_string())?;
        next.save(&paths).map_err(|e| e.to_string())?;
        self.bookmarks = next;
        cx.notify();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ls_engine::{ItemView, JobKind, JobSpec, JobState, JobView, Location, Op};
    use ls_vfs::VPath;

    fn job(id: i64, done: u64) -> Event {
        Event::Job(Box::new(JobView {
            rolling_back: false,
            link_expired: false,
            queue_position: None,
            id,
            kind: JobKind::Copy,
            label: String::new(),
            state: JobState::Running,
            created_ms: 0,
            finished_ms: None,
            error: None,
            total_items: 1,
            done_items: 0,
            failed_items: 0,
            skipped_items: 0,
            total_bytes: 100,
            done_bytes: done,
            scan_done: true,
            move_method: None,
            rate_bps: 0.0,
            spec: JobSpec::delete(vec![Location::local(VPath::root())]),
        }))
    }

    fn item(id: i64) -> Event {
        Event::Item(Box::new(ItemView {
            id,
            job_id: 1,
            op: Op::Transfer,
            phase: 0,
            src: None,
            dst: None,
            size: 0,
            state: ls_engine::ItemState::Done,
            bytes_done: 0,
            error: None,
            outcome: None,
            move_step: None,
        }))
    }

    #[test]
    fn coalesce_keeps_the_newest_state_of_each_job() {
        let out = coalesce(vec![job(1, 10), job(2, 5), item(7), job(1, 20), Event::JobRemoved { id: 3 }, job(1, 30)]);
        let seen: Vec<String> = out
            .iter()
            .map(|e| match e {
                Event::Job(j) => format!("job{}:{}", j.id, j.done_bytes),
                Event::Item(i) => format!("item{}", i.id),
                Event::JobRemoved { id } => format!("removed{id}"),
                _ => "other".into(),
            })
            .collect();
        assert_eq!(seen, ["job2:5", "item7", "removed3", "job1:30"]);
    }

    #[tokio::test]
    async fn a_burst_becomes_one_batch() {
        let (tx, rx) = unbounded_channel();
        let (btx, mut brx) = unbounded_channel();
        tokio::spawn(batch_events(rx, btx, Duration::from_millis(80)));
        for n in 0..500 {
            tx.send(job(1, n)).unwrap();
        }
        let first = brx.recv().await.unwrap();
        assert_eq!(first.len(), 1, "500 updates of one job reach the UI as one");
        assert!(matches!(&first[0], Event::Job(j) if j.done_bytes == 499));
        // Nothing more until something new happens.
        assert!(tokio::time::timeout(Duration::from_millis(150), brx.recv()).await.is_err());
        tx.send(job(2, 1)).unwrap();
        drop(tx);
        assert_eq!(brx.recv().await.unwrap().len(), 1);
        assert!(brx.recv().await.is_none());
    }

    #[test]
    fn appearance_setting_wins_over_the_system() {
        assert_eq!(theme_mode(Appearance::System, ThemeMode::Dark), ThemeMode::Dark);
        assert_eq!(theme_mode(Appearance::System, ThemeMode::Light), ThemeMode::Light);
        assert_eq!(theme_mode(Appearance::Light, ThemeMode::Dark), ThemeMode::Light);
        assert_eq!(theme_mode(Appearance::Dark, ThemeMode::Light), ThemeMode::Dark);
    }
}
