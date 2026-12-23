//! The main window: title bar, navigation, the page area and the status bar.

use crate::awake::{self, Awake};
use crate::bridge::{AppState, Channels, Core, HostEvent, Shared};
use crate::downloads::DownloadsPage;
use crate::files::FilesPage;
use crate::format::{human_rate, limit_text};
use crate::logpage::LogPage;
use crate::osnotify::{self, Coalescer, Note, Notifier};
use crate::queue::{JobFilter, JobList, QueueEvent, QueueModel, SharedQueue, notify_finished};
use crate::remotes::{OpenBookmark, RemotesPage};
use crate::settings::SettingsPage;
use crate::sync::center::now_ms;
use crate::tray::{self, Tray, TrayAction};
use crate::updates::{self, Release};
use crate::{dialogs, keys, sync, ui};
use gpui_kit::StatefulInteractiveElement as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::sidebar::{Sidebar, SidebarGroup, SidebarHeader, SidebarMenu, SidebarMenuItem};
use gpui_kit::component::status_bar::StatusBar;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{
    ActiveTheme as _, IconName, Sizable as _, StyledExt as _, ThemeMode, TitleBar, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyView, AppContext as _, Context, Entity, FocusHandle, InteractiveElement as _, IntoElement, ParentElement as _,
    Render, Styled as _, Subscription, Task, Window, div, px,
};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// How often the tray icon is asked what was clicked.
const TRAY_POLL: Duration = Duration::from_millis(150);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Files,
    Queue,
    Downloads,
    Sync,
    Remotes,
    Settings,
    Log,
}

impl Page {
    pub const ALL: [Page; 7] =
        [Page::Files, Page::Queue, Page::Downloads, Page::Sync, Page::Remotes, Page::Settings, Page::Log];

    pub fn title(self) -> &'static str {
        match self {
            Page::Files => "Files",
            Page::Queue => "Queue",
            Page::Downloads => "Downloads",
            Page::Sync => "Sync",
            Page::Remotes => "Remotes",
            Page::Settings => "Settings",
            Page::Log => "Log",
        }
    }
    /// The keys that open the page, from the shortcut table.
    pub fn shortcut(self) -> &'static str {
        let ix = Page::ALL.iter().position(|p| *p == self).unwrap_or(0);
        keys::SHORTCUTS[ix].keys_here()
    }
    /// Element id of the navigation entry.
    pub fn nav_id(self) -> &'static str {
        match self {
            Page::Files => "nav-files",
            Page::Queue => "nav-queue",
            Page::Downloads => "nav-downloads",
            Page::Sync => "nav-sync",
            Page::Remotes => "nav-remotes",
            Page::Settings => "nav-settings",
            Page::Log => "nav-log",
        }
    }
    fn icon(self) -> IconName {
        match self {
            Page::Files => IconName::Folder,
            Page::Queue => IconName::Inbox,
            Page::Downloads => IconName::ArrowDown,
            Page::Sync => IconName::RefreshCw,
            Page::Remotes => IconName::Globe,
            Page::Settings => IconName::Settings,
            Page::Log => IconName::Info,
        }
    }
}

pub struct Shell {
    page: Page,
    state: Entity<AppState>,
    queue: Entity<QueueModel>,
    pub files: Entity<FilesPage>,
    /// VFS-2: the files of remotes that are open for editing.
    pub edits: Entity<crate::files::edit::Edits>,
    sync_center: Entity<sync::center::SyncCenter>,
    queue_page: Entity<JobList>,
    pub downloads: Entity<DownloadsPage>,
    pub sync: Entity<sync::SyncPage>,
    remotes: Entity<RemotesPage>,
    pub settings: Entity<SettingsPage>,
    pub log: Entity<LogPage>,
    /// Holds the keyboard when no control of a page does, so shortcuts keep working.
    focus: FocusHandle,
    /// UI-18: notifications outside the window.
    notifier: Arc<dyn Notifier>,
    notes: Coalescer,
    /// UI-18: keeps the computer awake while transfers run.
    awake: Option<Box<dyn Awake>>,
    awake_on: bool,
    tray: Option<Tray>,
    /// SEC-6: a newer version that was found, if any.
    update: Option<Release>,
    update_fetch: Fetch,
    pub(crate) update_trust: updates::Trust,
    update_checked: Option<Instant>,
    /// The parts that reach outside the window are running (not in tests).
    system_started: bool,
    _subscriptions: Vec<Subscription>,
    _tasks: Vec<Task<()>>,
}

impl Shell {
    /// `Core` and the shared [`AppState`] must already be installed.
    pub fn new(channels: Channels, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = Shared::get(cx);
        let queue = cx.new(QueueModel::new);
        cx.set_global(SharedQueue(queue.clone()));
        let sync_center = sync::center::SyncCenter::install(cx);
        let edits = cx.new(|cx| crate::files::edit::Edits::new(window, cx));
        cx.set_global(crate::files::edit::SharedEdits(edits.clone()));
        let Channels { mut host, mut prompts, mut events } = channels;

        let queue_for_events = queue.clone();
        let pump_events = cx.spawn(async move |_, cx| {
            while let Some(batch) = events.recv().await {
                queue_for_events.update(cx, |q, cx| q.apply_batch(batch, cx));
            }
        });
        let pump_host = cx.spawn_in(window, async move |this, cx| {
            while let Some(event) = host.recv().await {
                let alive = this.update_in(cx, |this, window, cx| match event {
                    HostEvent::Show => tray::show_window(window, cx),
                    HostEvent::SettingsChanged => this.state.update(cx, |s, cx| s.reload(cx)),
                });
                if alive.is_err() {
                    break;
                }
            }
        });
        let pump_prompts = cx.spawn_in(window, async move |this, cx| {
            while let Some(request) = prompts.recv().await {
                let alive = this.update_in(cx, |_, window, cx| {
                    window.activate_window();
                    dialogs::open_prompt(request, window, cx);
                });
                if alive.is_err() {
                    break;
                }
            }
        });

        let on_queue = cx.subscribe_in(&queue, window, |this, _, event: &QueueEvent, window, cx| match event {
            QueueEvent::QuestionOpened(q) => {
                dialogs::open_question(q, window, cx);
                let label = this.queue.read(cx).state.job(q.job_id).map(|j| j.label.clone()).unwrap_or_default();
                let label = if label.is_empty() { "A transfer".to_string() } else { label };
                let note = Note::needs_answer(q.job_id, label, dialogs::question_title(&q.kind));
                this.os_note(note, window.is_window_active(), now_ms(), cx);
            }
            QueueEvent::QuestionClosed(id) => dialogs::close_question(*id, window, cx),
            QueueEvent::JobFinished(job) => {
                if this.state.read(cx).settings.ui.notifications {
                    notify_finished(job, window, cx);
                }
                if let Some(note) = Note::finished(job) {
                    this.os_note(note, window.is_window_active(), now_ms(), cx);
                }
            }
            // UI-12: a download handed over while the window was out of sight is announced.
            QueueEvent::DownloadArrived(job) => window.push_notification(
                Notification::info(format!("A download was added from outside this window: {}", job.label)),
                cx,
            ),
            QueueEvent::Problem(text) => window.push_notification(Notification::error(text.clone()), cx),
            QueueEvent::SettingsChanged | QueueEvent::FoldersChanged(_) | QueueEvent::TreesChanged(_) => {}
        });
        // SYNC-13: an automatic run that needs a person says so wherever they are.
        let on_sync = cx.subscribe_in(&sync_center, window, |_, _, event: &sync::center::SyncEvent, window, cx| {
            let sync::center::SyncEvent::Attention(text) = event;
            window.push_notification(Notification::warning(text.clone()), cx);
        });
        let on_sync_change = cx.observe(&sync_center, |_, _, cx| cx.notify());
        // UI-10: look at the clipboard when the window comes to the front.
        let on_activation = cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() {
                // High contrast may have been switched while the window was away.
                if this.system_started {
                    this.state.update(cx, |s, cx| s.ask_the_system(cx));
                }
                this.check_clipboard(window, cx);
            }
        });
        let on_state = cx.observe(&state, |this, _, cx| {
            this.sync_awake(cx);
            this.maybe_check_for_updates(cx);
            cx.notify();
        });
        let on_queue_change = cx.observe(&queue, |this, _, cx| {
            this.sync_awake(cx);
            cx.notify();
        });
        // UI-19: follow the operating system while the setting says "System".
        let on_appearance = cx.observe_window_appearance(window, |this, window, cx| {
            let mode = ThemeMode::from(window.appearance());
            this.state.update(cx, |s, cx| s.set_system_mode(mode, cx));
        });

        let remotes = cx.new(|cx| RemotesPage::new(window, cx));
        let on_place = cx.subscribe_in(&remotes, window, |this, _, OpenBookmark(b): &OpenBookmark, window, cx| {
            this.files.update(cx, |files, cx| files.open_bookmark(b, window, cx));
            this.go_to(Page::Files, window, cx);
        });

        Self {
            page: Page::Files,
            state,
            sync_center,
            queue,
            files: cx.new(|cx| FilesPage::new(window, cx)),
            edits,
            queue_page: cx.new(|cx| JobList::new(JobFilter::All, cx)),
            downloads: cx.new(|cx| DownloadsPage::new(window, cx)),
            sync: cx.new(|cx| sync::SyncPage::new(window, cx)),
            remotes,
            settings: cx.new(|cx| SettingsPage::new(window, cx)),
            log: cx.new(LogPage::new),
            focus: cx.focus_handle(),
            notifier: Arc::new(osnotify::Silent),
            notes: Coalescer::default(),
            awake: None,
            awake_on: false,
            tray: None,
            update: None,
            update_fetch: Fetch::Idle,
            update_trust: updates::Trust::default(),
            update_checked: None,
            system_started: false,
            _subscriptions: vec![
                on_place,
                on_queue,
                on_activation,
                on_sync,
                on_sync_change,
                on_state,
                on_queue_change,
                on_appearance,
            ],
            _tasks: vec![pump_events, pump_host, pump_prompts],
        }
    }

    /// Start what reaches outside the window: the tray icon, system
    /// notifications, sleep prevention and the update check. Called once by the
    /// real app; tests leave it out and attach fakes instead.
    pub fn start_system(&mut self, background: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.system_started = true;
        self.state.update(cx, |s, cx| s.ask_the_system(cx));
        self.settings.update(cx, |s, cx| s.set_extension_runner(Arc::new(crate::extension::LsyncRunner), cx));
        self.notifier = Arc::new(osnotify::SystemNotifier);
        self.awake = Some(Box::new(awake::SystemAwake::start()));
        match Tray::new(&tray::tooltip(0, 0, 0.0)) {
            Ok(tray) => {
                crate::debug_log!("the tray icon was created");
                self.tray = Some(tray);
            }
            Err(e) => crate::debug_log!("no tray icon: {e}"),
        }
        // With "close to tray" on, closing the window hides it and the app keeps running.
        let shell = cx.entity();
        window.on_window_should_close(cx, move |window, cx| {
            shell.update(cx, |this, cx| this.close_requested(window, cx))
        });
        if self.tray.is_some() {
            let poll = cx.spawn_in(window, async move |this, cx| {
                let mut round = 0u32;
                loop {
                    cx.background_executor().timer(TRAY_POLL).await;
                    round = round.wrapping_add(1);
                    let alive =
                        this.update_in(cx, |this, window, cx| this.poll_tray(round.is_multiple_of(7), window, cx));
                    if alive.is_err() {
                        break;
                    }
                }
            });
            self._tasks.push(poll);
        }
        let updates = cx.spawn(async move |this, cx| {
            loop {
                if this.update(cx, |this, cx| this.maybe_check_for_updates(cx)).is_err() {
                    break;
                }
                cx.background_executor().timer(Duration::from_secs(3600)).await;
            }
        });
        self._tasks.push(updates);
        if background {
            // Started with the computer: wait out of the way until asked for.
            if tray::close_hides(self.state.read(cx).settings.ui.close_to_tray, self.tray.is_some()) {
                tray::hide_window(window, cx);
            } else {
                window.minimize_window();
            }
        }
        self.sync_awake(cx);
    }

    /// The window's close button was pressed. True: really close (and quit).
    fn close_requested(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if tray::close_hides(self.state.read(cx).settings.ui.close_to_tray, self.tray.is_some()) {
            tray::hide_window(window, cx);
            return false;
        }
        true
    }

    fn poll_tray(&mut self, refresh_tooltip: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tray) = &mut self.tray else { return };
        if refresh_tooltip {
            let queue = &self.queue.read(cx).state;
            tray.set_tooltip(&tray::tooltip(queue.active_count(), queue.waiting_count(), queue.total_rate()));
        }
        for action in tray.poll() {
            self.tray_action(action, window, cx);
        }
    }

    /// Carry out what was chosen on the tray icon.
    pub fn tray_action(&mut self, action: TrayAction, window: &mut Window, cx: &mut Context<Self>) {
        match action {
            TrayAction::Open => tray::show_window(window, cx),
            TrayAction::PauseAll => self.queue.update(cx, |q, cx| q.pause_all(cx)),
            TrayAction::ResumeAll => self.queue.update(cx, |q, cx| q.resume_all(cx)),
            TrayAction::Quit => cx.quit(),
        }
    }

    /// Replace the notification service (tests record instead of showing).
    pub fn set_notifier(&mut self, notifier: Arc<dyn Notifier>) {
        self.notifier = notifier;
    }

    /// Something happened to a job. It is told outside the window when the
    /// setting is on and the window is not in front, coalesced over two seconds.
    pub fn os_note(&mut self, note: Note, window_in_front: bool, now_ms: i64, cx: &mut Context<Self>) {
        if !osnotify::wanted(self.state.read(cx).settings.ui.notifications, window_in_front) {
            return;
        }
        if self.notes.push(note, now_ms) {
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(Duration::from_millis(osnotify::WINDOW_MS as u64 + 50)).await;
                let _ = this.update(cx, |this, _| this.flush_notes(crate::sync::center::now_ms()));
            })
            .detach();
        }
    }

    /// Show what has been collected, if its two seconds are over.
    pub fn flush_notes(&mut self, now_ms: i64) {
        if let Some((title, body)) = self.notes.flush(now_ms) {
            self.notifier.show(&title, &body);
        }
    }

    /// Replace what keeps the computer awake (tests record instead).
    pub fn set_awake(&mut self, awake: Box<dyn Awake>) {
        self.awake = Some(awake);
    }

    fn sync_awake(&mut self, cx: &mut Context<Self>) {
        let running = self.queue.read(cx).state.active_count();
        self.apply_awake(running, cx);
    }

    /// Keep the computer awake exactly while jobs run and the setting is on.
    pub fn apply_awake(&mut self, running_jobs: usize, cx: &mut Context<Self>) {
        let want = awake::wanted(self.state.read(cx).settings.ui.prevent_sleep, running_jobs);
        if want != self.awake_on {
            self.awake_on = want;
            if let Some(awake) = &self.awake {
                awake.set(want);
            }
        }
    }

    fn maybe_check_for_updates(&mut self, cx: &mut Context<Self>) {
        let on = self.state.read(cx).settings.privacy.check_for_updates;
        let recently = self.update_checked.is_some_and(|at| at.elapsed() < updates::CHECK_EVERY);
        if self.system_started && on && !recently {
            self.check_for_updates(updates::endpoint(), cx);
        }
    }

    /// SEC-6: ask once whether a newer version exists. A failure changes nothing on screen.
    pub fn check_for_updates(&mut self, url: String, cx: &mut Context<Self>) {
        self.update_checked = Some(Instant::now());
        let trust = self.update_trust.clone();
        let asked = Core::get(cx).spawn(async move { updates::check(&url, env!("CARGO_PKG_VERSION"), &trust).await });
        cx.spawn(async move |this, cx| match asked.await {
            Ok(Ok(Some(release))) => {
                let _ = this.update(cx, |this, cx| {
                    // A package that is being fetched, or is there, belongs to the release it was asked for.
                    if this.update.as_ref() != Some(&release) && !matches!(this.update_fetch, Fetch::Running(_)) {
                        this.update = Some(release);
                        this.update_fetch = Fetch::Idle;
                    }
                    cx.notify();
                });
            }
            Ok(Ok(None)) => crate::debug_log!("update check: this version is current"),
            Ok(Err(e)) => crate::debug_log!("update check failed: {e}"),
            Err(e) => crate::debug_log!("update check stopped: {e}"),
        })
        .detach();
    }

    /// SEC-6: fetch the package of the newer version and check its signature. Installing it is
    /// left to the person.
    fn fetch_update(&mut self, cx: &mut Context<Self>) {
        let offer = self.update.as_ref().and_then(|r| updates::offer(r, &self.update_trust));
        let Some(offer) = offer.filter(|_| !matches!(self.update_fetch, Fetch::Running(_))) else { return };
        let received = Arc::new(AtomicU64::new(0));
        self.update_fetch = Fetch::Running(received.clone());
        cx.notify();
        let trust = self.update_trust.clone();
        let folder = self.state.read(cx).settings.downloads.default_dir();
        let fetched = Core::get(cx).spawn(async move { updates::fetch(&offer, &trust, &folder, &received).await });
        // The size in the notice moves while the bytes come.
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(500)).await;
                let more = this.update(cx, |this, cx| {
                    cx.notify();
                    matches!(this.update_fetch, Fetch::Running(_))
                });
                if !matches!(more, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
        cx.spawn(async move |this, cx| {
            let result = fetched.await.unwrap_or_else(|e| Err(e.to_string()));
            let _ = this.update(cx, |this, cx| {
                this.update_fetch = match result {
                    Ok(path) => Fetch::Ready(path),
                    Err(why) => Fetch::Failed(why),
                };
                cx.notify();
            });
        })
        .detach();
    }

    #[cfg(test)]
    pub fn queue_state<'a>(&self, cx: &'a gpui_kit::App) -> &'a crate::queue::QueueState {
        &self.queue.read(cx).state
    }

    /// The list of the Queue page (tests look at what it scrolls to).
    #[cfg(test)]
    pub fn queue_list(&self) -> Entity<JobList> {
        self.queue_page.clone()
    }

    #[cfg(test)]
    pub fn show_update_for_test(&mut self, version: &str, cx: &mut Context<Self>) {
        self.update = Some(Release { version: version.into(), page: None, files: vec![] });
        cx.notify();
    }

    pub fn update_available(&self) -> Option<&Release> {
        self.update.as_ref()
    }

    /// Offer a link that was copied elsewhere, if the setting asks for it. Never starts a download.
    pub fn check_clipboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.state.read(cx).settings.downloads.clipboard_watch {
            return;
        }
        let offered = self.downloads.update(cx, |d, cx| d.offer_from_clipboard(cx));
        if offered && self.page != Page::Downloads {
            window.push_notification(
                Notification::info("You copied a link. It is waiting on the Downloads page if you want to add it."),
                cx,
            );
        }
    }

    pub fn page(&self) -> Page {
        self.page
    }

    pub fn show_page(&mut self, page: Page, cx: &mut Context<Self>) {
        if self.page != page {
            self.page = page;
            cx.notify();
        }
    }

    /// Open a page from the keyboard and put the keyboard on its main part (UI-17).
    pub fn go_to(&mut self, page: Page, window: &mut Window, cx: &mut Context<Self>) {
        self.show_page(page, cx);
        match page {
            Page::Files => self.files.update(cx, |files, cx| files.focus_pane(None, window, cx)),
            Page::Queue => self.queue_page.read(cx).focus.clone().focus(window, cx),
            Page::Log => self.log.read(cx).focus.clone().focus(window, cx),
            // The first Tab goes to the page's first control.
            _ => self.focus.focus(window, cx),
        }
    }

    fn page_view(&self) -> AnyView {
        match self.page {
            Page::Files => self.files.clone().into(),
            Page::Queue => self.queue_page.clone().into(),
            Page::Downloads => self.downloads.clone().into(),
            Page::Sync => self.sync.clone().into(),
            Page::Remotes => self.remotes.clone().into(),
            Page::Settings => self.settings.clone().into(),
            Page::Log => self.log.clone().into(),
        }
    }
}

/// The status bar's three facts (UI-12): what is running, how fast, and the limit in force.
pub fn status_texts(
    active: usize,
    waiting: usize,
    rate: f64,
    limit_down: u64,
    limit_up: u64,
) -> (String, String, String) {
    let transfers = match (active, waiting) {
        (0, 0) => "No transfers running".to_string(),
        (0, w) => format!("No transfers running, {w} waiting"),
        (1, 0) => "1 transfer running".to_string(),
        (a, 0) => format!("{a} transfers running"),
        (1, w) => format!("1 transfer running, {w} waiting"),
        (a, w) => format!("{a} transfers running, {w} waiting"),
    };
    let speed = if active == 0 { "0 B/s".to_string() } else { human_rate(rate) };
    let limit = if limit_down == 0 && limit_up == 0 {
        "Speed limit: none".to_string()
    } else {
        format!("Speed limit: down {}, up {}", limit_text(limit_down), limit_text(limit_up))
    };
    (transfers, speed, limit)
}

impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // UI-17: the shortcuts are found from whatever has the keyboard, so
        // something always has it (at the start, and after a control goes away).
        if window.focused(cx).is_none() {
            self.focus.focus(window, cx);
        }
        let queue = &self.queue.read(cx).state;
        let (active, waiting, attention, rate) =
            (queue.active_count(), queue.waiting_count(), queue.attention_count(), queue.total_rate());
        let limits = Core::get(cx).engine.settings();
        let (transfers, speed, limit) = status_texts(active, waiting, rate, limits.limit_down_bps, limits.limit_up_bps);
        let config_error = self.state.read(cx).error.clone();
        let current = self.page;
        let update = self.update.clone();
        let fetch = self.update_fetch.clone();
        let sync_attention = self.sync_center.read(cx).attention_count();

        let items = Page::ALL.map(|page| {
            let mut item = SidebarMenuItem::new(page.title())
                .id(page.nav_id())
                .icon(page.icon())
                .active(current == page)
                .accessibility_label(format!("{} ({})", page.title(), keys::display(page.shortcut())))
                .on_click(cx.listener(move |this, _, _, cx| this.show_page(page, cx)));
            if page == Page::Queue && attention > 0 {
                item = item.suffix(move |_, _| Tag::warning().small().child(format!("{attention} need attention")));
            }
            if page == Page::Sync && sync_attention > 0 {
                item =
                    item.suffix(move |_, _| Tag::warning().small().child(format!("{sync_attention} need attention")));
            }
            item
        });
        let theme = cx.theme();

        v_flex()
            .id("shell")
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &keys::GoFiles, window, cx| this.go_to(Page::Files, window, cx)))
            .on_action(cx.listener(|this, _: &keys::GoQueue, window, cx| this.go_to(Page::Queue, window, cx)))
            .on_action(cx.listener(|this, _: &keys::GoDownloads, window, cx| this.go_to(Page::Downloads, window, cx)))
            .on_action(cx.listener(|this, _: &keys::GoSync, window, cx| this.go_to(Page::Sync, window, cx)))
            .on_action(cx.listener(|this, _: &keys::GoRemotes, window, cx| this.go_to(Page::Remotes, window, cx)))
            .on_action(cx.listener(|this, _: &keys::GoSettings, window, cx| this.go_to(Page::Settings, window, cx)))
            .on_action(cx.listener(|this, _: &keys::GoLog, window, cx| this.go_to(Page::Log, window, cx)))
            .on_action(|_: &keys::ShowShortcuts, window, cx| crate::logpage::open_shortcuts(window, cx))
            .on_action(|_: &keys::ShowAbout, window, cx| crate::about::open_about(window, cx))
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(TitleBar::new().child(div().text_sm().child(format!("Lumiere Sync — {}", current.title()))))
            .when_some(config_error, |this, error| {
                this.child(
                    ui::text(
                        "config-error",
                        format!("The saved configuration could not be read, so defaults are in use: {error}. The file was left as it is. Correct it and start Lumiere Sync again."),
                    )
                    .px_3()
                    .py_1()
                    .text_sm()
                    .bg(theme.danger)
                    .text_color(theme.danger_foreground),
                )
            })
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .items_stretch()
                    .child(
                        Sidebar::new("navigation")
                            .w(px(210.))
                            .header(SidebarHeader::new().child(div().font_semibold().child("Lumiere Sync")))
                            .child(SidebarGroup::new("Go to").child(SidebarMenu::new().children(items)))
                            .child(
                                // The version is readable here without opening anything.
                                SidebarGroup::new("About").child(
                                    SidebarMenu::new().child(
                                        SidebarMenuItem::new(format!("Version {}", crate::about::VERSION))
                                            .id("nav-about")
                                            .icon(IconName::Info)
                                            .accessibility_label(format!(
                                                "About Lumiere Sync, version {} ({})",
                                                crate::about::VERSION,
                                                keys::display("shift-f1")
                                            ))
                                            .on_click(|_, window, cx| crate::about::open_about(window, cx)),
                                    ),
                                ),
                            ),
                    )
                    .child(div().id("page").flex_1().min_w_0().min_h_0().child(self.page_view())),
            )
            .child(
                StatusBar::new()
                    .left(ui::text("status-transfers", transfers))
                    .when(attention > 0, |bar| {
                        bar.left(
                            ui::text("status-attention", format!("{attention} waiting for your answer"))
                                .text_color(theme.warning),
                        )
                    })
                    .when_some(update, |bar, release| {
                        let offered = updates::offer(&release, &self.update_trust).is_some();
                        let (notice, button) = fetch.describe(&release.version);
                        bar.right(
                            h_flex()
                                .gap_2()
                                .child(
                                    // A long reason is cut on screen; the tooltip and screen readers have all of it.
                                    ui::text("update-notice", notice.clone()).max_w(px(330.)).truncate().tooltip(
                                        move |window, cx| {
                                            gpui_kit::component::tooltip::Tooltip::new(notice.clone()).build(window, cx)
                                        },
                                    ),
                                )
                                .when_some(button.filter(|_| offered), |row, label| {
                                    row.child(Button::new("update-get").xsmall().label(label).on_click(cx.listener(
                                        |this, _, _, cx| match &this.update_fetch {
                                            Fetch::Ready(path) => cx.reveal_path(path),
                                            _ => this.fetch_update(cx),
                                        },
                                    )))
                                })
                                .when_some(release.page, |row, page| {
                                    row.child(
                                        Button::new("update-page").xsmall().ghost().label("Release page").on_click(
                                            cx.listener(move |_, _, _, cx| {
                                                // Only the project's own pages are ever opened.
                                                if updates::page_allowed(&page) {
                                                    cx.open_url(&page);
                                                }
                                            }),
                                        ),
                                    )
                                }),
                        )
                    })
                    .right(ui::text("status-speed", speed))
                    .right(ui::text("status-limit", limit)),
            )
    }
}

/// The package of a newer version.
#[derive(Debug, Clone)]
enum Fetch {
    Idle,
    /// Bytes so far.
    Running(Arc<AtomicU64>),
    Ready(PathBuf),
    Failed(String),
}

impl Fetch {
    /// The notice in the status bar and the label of its button.
    fn describe(&self, version: &str) -> (String, Option<&'static str>) {
        match self {
            Fetch::Idle => (format!("Version {version} is available"), Some("Download")),
            Fetch::Running(received) => {
                let size = crate::format::human(received.load(Ordering::Relaxed));
                (format!("Downloading version {version}: {size}"), None)
            }
            Fetch::Ready(_) => {
                (format!("Version {version} is downloaded and its signature is right"), Some("Show in folder"))
            }
            Fetch::Failed(why) => (format!("Version {version} was not downloaded: {why}"), Some("Retry")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_bar_wording() {
        let (t, s, l) = status_texts(0, 0, 0.0, 0, 0);
        assert_eq!((t.as_str(), s.as_str(), l.as_str()), ("No transfers running", "0 B/s", "Speed limit: none"));
        let (t, s, l) = status_texts(2, 3, 3.0 * 1024.0 * 1024.0, 1024 * 1024, 0);
        assert_eq!(t, "2 transfers running, 3 waiting");
        assert_eq!(s, "3.0 MiB/s");
        assert!(l.starts_with("Speed limit: down 1.0 MiB/s, up "), "{l}");
        assert_eq!(status_texts(1, 0, 0.0, 0, 0).0, "1 transfer running");
        assert_eq!(status_texts(0, 2, 0.0, 0, 0).0, "No transfers running, 2 waiting");
    }

    #[test]
    fn every_page_has_its_own_navigation_id() {
        let mut ids: Vec<_> = Page::ALL.iter().map(|p| p.nav_id()).collect();
        ids.dedup();
        assert_eq!(ids.len(), 7);
    }
}
