//! Edit in place (VFS-2): "View / Edit" on a file of a remote.
//!
//! The file is fetched into a folder of the app's cache and opened in the
//! program the system uses for it. The copy is then watched. When it has been
//! saved, a dialog asks whether to upload it, after the remote has been asked
//! whether its own copy changed in the meantime.
//!
//! Fetching and uploading are ordinary jobs, so they are in the queue with
//! their progress, and an upload is as safe as any other transfer.

use super::report_problem;
use crate::bridge::{Core, Shared};
use crate::dialogs;
use crate::format::{date, human};
use crate::keys::{self, DialogCancel};
use crate::queue::{QueueEvent, SharedQueue};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::dialog::DialogId;
use gpui_kit::component::notification::Notification;
use gpui_kit::component::{WindowExt as _, h_flex, v_flex};
use gpui_kit::{
    App, AppContext as _, Context, Entity, FocusHandle, Global, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, Styled as _, Subscription, Task, WeakEntity, Window,
};
use ls_backends::LocalBackend;
use ls_engine::{ConflictPolicy, Dest, JobId, JobOptions, JobSpec, JobState, JobView, Location};
use ls_vfs::{Entry, VersionPin};
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, SystemTime};

/// How often the copies on this computer are looked at.
pub const POLL: Duration = Duration::from_secs(2);
/// A copy nobody touched for this long is removed when the app starts.
const KEEP: Duration = Duration::from_secs(7 * 24 * 3600);
/// Fetching a file larger than this is asked about first.
const LARGE: u64 = 256 << 20;

// ---------------------------------------------------------------------------
// What can be decided without a window
// ---------------------------------------------------------------------------

/// What a copy on this computer looks like: enough to tell that it was saved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    pub modified: Option<SystemTime>,
    pub len: u64,
}

pub fn stamp(path: &Path) -> Option<Stamp> {
    let meta = std::fs::metadata(path).ok()?;
    meta.is_file().then(|| Stamp { modified: meta.modified().ok(), len: meta.len() })
}

/// One look at a watched copy. True once it differs from what was last
/// uploaded (or declined) and looked the same at two looks in a row: a program
/// that is still writing the file is not interrupted half way.
pub fn settled(seen: Option<Stamp>, pending: &mut Option<Stamp>, now: Option<Stamp>) -> bool {
    // A copy that is missing is being replaced by its program, or was removed by hand.
    if now.is_none() || now == seen {
        *pending = None;
        return false;
    }
    if *pending == now {
        return true;
    }
    *pending = now;
    false
}

/// A name every system can keep, as close to the original as possible: the
/// ending decides which program opens the file.
pub fn safe_name(name: &str) -> String {
    let mut out: String =
        name.chars()
            .map(|c| {
                if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*' | '\\' | '/') {
                    '_'
                } else {
                    c
                }
            })
            .collect();
    while out.ends_with(['.', ' ']) {
        out.pop();
    }
    let out = out.trim_start().to_string();
    if out.is_empty() {
        return "file".into();
    }
    // Windows keeps CON, NUL and the like for itself, whatever the ending.
    let stem = out.split('.').next().unwrap_or_default().to_ascii_uppercase();
    let device = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.ends_with(|c: char| c.is_ascii_digit() && c != '0'));
    if device { format!("_{out}") } else { out }
}

/// Where the copy of `remote` is kept: a folder of its own, so two files with
/// the same name from different places do not meet.
pub fn cache_path(dir: &Path, remote: &Location) -> PathBuf {
    use sha2::{Digest as _, Sha256};
    let mut hash = Sha256::new();
    hash.update(remote.remote.as_bytes());
    hash.update([0]);
    hash.update(remote.path.as_str().as_bytes());
    let folder: String = hash.finalize().iter().take(8).map(|b| format!("{b:02x}")).collect();
    dir.join(folder).join(safe_name(remote.name()))
}

/// Does the system run a file with this name when it is opened?
/// `os` is spelled as in `std::env::consts::OS`.
pub fn runs_when_opened(name: &str, os: &str) -> bool {
    let Some((_, ending)) = name.rsplit_once('.') else { return false };
    let ending = ending.to_ascii_lowercase();
    let programs: &[&str] = match os {
        "windows" => &[
            "exe", "com", "bat", "cmd", "msi", "scr", "pif", "vbs", "vbe", "js", "jse", "wsf", "wsh", "hta", "lnk",
            "reg", "jar",
        ],
        "macos" => &["app", "command", "pkg", "jar"],
        _ => &["desktop", "appimage", "run", "jar"],
    };
    programs.contains(&ending.as_str())
}

/// What to ask before a file is fetched and opened, if anything. The second
/// value says that the keyboard starts on Cancel.
pub fn open_warning(name: &str, size: u64, os: &str) -> Option<(String, bool)> {
    if runs_when_opened(name, os) {
        return Some((
            format!(
                "“{name}” is a program or a script. Opening it may run it on this computer. Open it only if you trust where it comes from."
            ),
            true,
        ));
    }
    (size > LARGE)
        .then(|| (format!("“{name}” is {}. All of it is copied to this computer before it opens.", human(size)), false))
}

/// What the remote holds now, compared with what was fetched or last uploaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteNow {
    Same,
    Changed { size: u64, mtime_ms: Option<i64> },
    Gone,
    Unknown(String),
}

impl RemoteNow {
    fn of(pin: Option<&VersionPin>, found: Result<Option<Entry>, String>) -> Self {
        match (found, pin) {
            (Err(e), _) => RemoteNow::Unknown(e),
            (Ok(None), _) => RemoteNow::Gone,
            (Ok(Some(entry)), Some(pin)) if !pin.matches(&entry) => {
                RemoteNow::Changed { size: entry.size, mtime_ms: entry.mtime_ms }
            }
            (Ok(Some(_)), _) => RemoteNow::Same,
        }
    }

    /// Uploading replaces something the person has not seen.
    pub fn needs_care(&self) -> bool {
        matches!(self, RemoteNow::Changed { .. } | RemoteNow::Unknown(_))
    }
}

/// The question after a save, one paragraph per entry.
pub fn upload_question(remote: &Location, now: &RemoteNow, last_failure: Option<&str>) -> Vec<String> {
    let (name, place) = (remote.name(), &remote.remote);
    let mut text = vec![format!("You saved changes to “{name}”, which was opened from {remote}.")];
    if let Some(why) = last_failure {
        text.push(format!("The last upload did not finish: {why}"));
    }
    text.push(match now {
        RemoteNow::Same => format!("Upload it to {place}? It replaces the file there."),
        RemoteNow::Changed { size, mtime_ms } => {
            let when = date(*mtime_ms);
            let when = if when.is_empty() { String::new() } else { format!(", changed {when}") };
            format!(
                "Warning: the file on {place} has also changed since you opened it (now {}{when}). Uploading replaces that version with yours.",
                human(*size)
            )
        }
        RemoteNow::Gone => format!("The file is no longer on {place}. Uploading puts it there again."),
        RemoteNow::Unknown(why) => format!(
            "{place} could not be asked whether its copy has changed: {why}. Uploading replaces whatever is there."
        ),
    });
    text
}

/// Remove the copies in `dir` that nobody touched for `keep`. Returns how many.
pub fn sweep(dir: &Path, keep: Duration, now: SystemTime) -> usize {
    let Ok(folders) = std::fs::read_dir(dir) else { return 0 };
    let old = |path: &Path| {
        std::fs::metadata(path)
            .and_then(|m| m.modified())
            .is_ok_and(|at| now.duration_since(at).is_ok_and(|age| age > keep))
    };
    let mut removed = 0;
    for folder in folders.flatten().map(|f| f.path()) {
        let all_old = match std::fs::read_dir(&folder) {
            Ok(files) => files.flatten().all(|f| old(&f.path())) && old(&folder),
            Err(_) => false,
        };
        if all_old && std::fs::remove_dir_all(&folder).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Take a copy and its folder away. The folder holds nothing else.
fn remove_copy(local: &Path) {
    let _ = std::fs::remove_file(local);
    if let Some(folder) = local.parent() {
        let _ = std::fs::remove_dir(folder);
    }
}

// ---------------------------------------------------------------------------
// The files being edited
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// The copy is on its way to this computer.
    Fetching,
    /// The copy is open in its program.
    Watching,
    /// The copy was saved; the question is on its way or on screen.
    Asking,
    Uploading,
}

struct Edit {
    remote: Location,
    local: PathBuf,
    phase: Phase,
    /// The fetch or the upload that is running.
    job: Option<JobId>,
    /// The remote file as fetched or last uploaded. `None` until it is known.
    pin: Option<VersionPin>,
    /// The copy as it was when it last matched the remote, or was last declined.
    seen: Option<Stamp>,
    /// A change seen at the last look, waiting to settle.
    pending: Option<Stamp>,
    /// The copy as it was when its upload started.
    uploading: Option<Stamp>,
    /// Stop watching once the upload is done.
    finish: bool,
    /// Why the last upload did not finish.
    failure: Option<String>,
}

pub struct Edits {
    edits: Vec<Edit>,
    _subscriptions: Vec<Subscription>,
    _poll: Task<()>,
}

/// Handle to the files being edited. Installed by the main window.
#[derive(Clone)]
pub struct SharedEdits(pub Entity<Edits>);

impl Global for SharedEdits {}

/// "View / Edit" on a file of a remote: ask first where that is called for, then fetch and open it.
pub fn open(target: Location, size: u64, window: &mut Window, cx: &mut App) {
    let Some(edits) = cx.try_global::<SharedEdits>().map(|e| e.0.clone()) else { return };
    let known = edits.read(cx).phase_of(&target).is_some();
    match open_warning(target.name(), size, std::env::consts::OS) {
        Some((warning, careful)) if !known => {
            let title = format!("Open “{}”?", target.name());
            dialogs::confirm(title, warning, "Open it", careful, window, cx, move |window, cx| {
                edits.update(cx, |e, cx| e.start(target.clone(), window, cx))
            });
        }
        _ => edits.update(cx, |e, cx| e.start(target, window, cx)),
    }
}

/// The options of a fetch or an upload: as the settings say, but the copy is always replaced.
fn job_options(cx: &App) -> JobOptions {
    let defaults = ls_remotes::job_options(&Shared::get(cx).read(cx).settings);
    JobOptions { conflict: ConflictPolicy::Overwrite, ..defaults }
}

impl Edits {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let queue = SharedQueue::get(cx);
        let on_queue = cx.subscribe_in(&queue, window, |this, _, event: &QueueEvent, window, cx| {
            if let QueueEvent::JobFinished(job) = event {
                this.job_finished(job, window, cx);
            }
        });
        let poll = cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(POLL).await;
                if this.update_in(cx, |this, window, cx| this.check(window, cx)).is_err() {
                    break;
                }
            }
        });
        let core = Core::get(cx);
        let dir = core.paths.edit_cache_dir();
        core.rt.spawn_blocking(move || sweep(&dir, KEEP, SystemTime::now()));
        Self { edits: vec![], _subscriptions: vec![on_queue], _poll: poll }
    }

    pub fn phase_of(&self, remote: &Location) -> Option<Phase> {
        self.edits.iter().find(|e| e.remote == *remote).map(|e| e.phase)
    }

    /// Where the copy of a file being edited is.
    pub fn copy_of(&self, remote: &Location) -> Option<&Path> {
        self.edits.iter().find(|e| e.remote == *remote).map(|e| e.local.as_path())
    }

    /// What the remote holds is known, so a later change to it can be told.
    #[cfg(test)]
    pub fn knows_remote(&self, remote: &Location) -> bool {
        self.edits.iter().any(|e| e.remote == *remote && e.pin.is_some())
    }

    fn edit_mut(&mut self, remote: &Location) -> Option<&mut Edit> {
        self.edits.iter_mut().find(|e| e.remote == *remote)
    }

    fn forget(&mut self, remote: &Location) -> Option<Edit> {
        let ix = self.edits.iter().position(|e| e.remote == *remote)?;
        Some(self.edits.remove(ix))
    }

    /// Fetch `remote` and open it, or show the copy that is already open.
    pub fn start(&mut self, remote: Location, window: &mut Window, cx: &mut Context<Self>) {
        let name = remote.name().to_string();
        if let Some(edit) = self.edits.iter().find(|e| e.remote == remote) {
            let text = if edit.phase == Phase::Fetching {
                format!("“{name}” is still being fetched. It opens when it is here.")
            } else {
                cx.open_with_system(&edit.local);
                format!("“{name}” is already being edited. This is the copy with your changes.")
            };
            window.push_notification(Notification::info(text), cx);
            return;
        }
        let core = Core::get(cx).clone();
        let local = cache_path(&core.paths.edit_cache_dir(), &remote);
        let place = local
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .map_err(|e| e.to_string())
            .and_then(|()| LocalBackend::vpath_for(&local).map_err(|e| e.message));
        let dest = match place {
            Ok(dest) => Location::local(dest),
            Err(e) => {
                report_problem(
                    format!("“{name}” was not opened: no copy can be kept at {} ({e}).", local.display()),
                    cx,
                );
                return;
            }
        };
        let mut spec = JobSpec::copy(vec![remote.clone()], Dest::Exact(dest));
        spec.label = format!("Open {name} for editing");
        spec.options = job_options(cx);
        let (engine, session, asked) = (core.engine.clone(), core.session.clone(), remote.clone());
        let work = core.spawn(async move {
            let backend = engine.backend(&asked.remote).await.map_err(|e| e.message)?;
            let entry = backend.stat(&asked.path).await.map_err(|e| e.message)?;
            if entry.is_dir() {
                return Err("it is a folder".to_string());
            }
            let id = session.submit(spec).await.map_err(|e| e.message)?;
            Ok((entry, id))
        });
        self.edits.push(Edit {
            remote: remote.clone(),
            local,
            phase: Phase::Fetching,
            job: None,
            pin: None,
            seen: None,
            pending: None,
            uploading: None,
            finish: false,
            failure: None,
        });
        cx.spawn_in(window, async move |this, cx| {
            let outcome = work.await.unwrap_or_else(|e| Err(e.to_string()));
            let _ = this.update_in(cx, |this, window, cx| match outcome {
                Ok((entry, id)) => {
                    if let Some(edit) = this.edit_mut(&remote) {
                        edit.pin = Some(VersionPin::from_entry(&entry));
                    }
                    this.follow(&remote, id, window, cx);
                }
                Err(e) => {
                    if let Some(edit) = this.forget(&remote) {
                        remove_copy(&edit.local);
                    }
                    report_problem(format!("“{}” was not opened: {e}", remote.name()), cx);
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// The job of an edit has a number now. It may already be over.
    fn follow(&mut self, remote: &Location, id: JobId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(edit) = self.edit_mut(remote) else { return };
        edit.job = Some(id);
        let over = SharedQueue::get(cx).read(cx).state.job(id).filter(|j| j.state.is_finished()).cloned();
        if let Some(job) = over {
            self.job_finished(&job, window, cx);
        }
    }

    fn job_finished(&mut self, job: &JobView, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.edits.iter().position(|e| e.job == Some(job.id)) else { return };
        let done = job.state == JobState::Done;
        let cancelled = job.state == JobState::Cancelled;
        let why = job.error.clone().unwrap_or_else(|| "the Queue page has the details".into());
        let edit = &mut self.edits[ix];
        edit.job = None;
        let (remote, name, place) = (edit.remote.clone(), edit.remote.name().to_string(), edit.remote.remote.clone());
        match edit.phase {
            Phase::Fetching if done => {
                edit.seen = stamp(&edit.local);
                edit.phase = Phase::Watching;
                cx.open_with_system(&edit.local);
                window.push_notification(
                    Notification::info(format!(
                        "“{name}” is open. When you save it, this window asks whether to upload it to {place}."
                    )),
                    cx,
                );
            }
            Phase::Fetching => {
                let edit = self.edits.remove(ix);
                remove_copy(&edit.local);
                if !cancelled {
                    report_problem(
                        format!("“{name}” was not opened: it could not be fetched from {place} ({why})."),
                        cx,
                    );
                }
            }
            Phase::Uploading if done => {
                edit.seen = edit.uploading.take();
                edit.failure = None;
                // What is there now is ours; until that is read, there is nothing to compare with.
                edit.pin = None;
                if edit.finish {
                    let edit = self.edits.remove(ix);
                    remove_copy(&edit.local);
                    window.push_notification(
                        Notification::success(format!("“{name}” was uploaded to {place}. It is not watched any more.")),
                        cx,
                    );
                } else {
                    edit.phase = Phase::Watching;
                    self.read_pin(remote, cx);
                    window.push_notification(
                        Notification::success(format!(
                            "“{name}” was uploaded to {place}. Save it again to upload it again."
                        )),
                        cx,
                    );
                }
            }
            Phase::Uploading => {
                edit.phase = Phase::Watching;
                edit.pending = None;
                edit.finish = false;
                if cancelled {
                    // Stopped by hand: asked again at the next save.
                    edit.seen = edit.uploading.take();
                } else {
                    // Asked again at the next look, with the reason.
                    edit.uploading = None;
                    edit.failure = Some(why);
                }
            }
            Phase::Watching | Phase::Asking => {}
        }
        cx.notify();
    }

    /// Remember what the remote holds after an upload, to compare with at the next save.
    fn read_pin(&mut self, remote: Location, cx: &mut Context<Self>) {
        let core = Core::get(cx).clone();
        let (engine, asked) = (core.engine.clone(), remote.clone());
        let work = core.spawn(async move {
            let backend = engine.backend(&asked.remote).await?;
            backend.stat(&asked.path).await
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(entry)) = work.await {
                let _ = this.update(cx, |this, _| {
                    if let Some(edit) = this.edit_mut(&remote) {
                        edit.pin = Some(VersionPin::from_entry(&entry));
                    }
                });
            }
        })
        .detach();
    }

    /// Look at every watched copy; ask about those that were saved.
    pub fn check(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut saved = vec![];
        for edit in self.edits.iter_mut().filter(|e| e.phase == Phase::Watching) {
            if settled(edit.seen, &mut edit.pending, stamp(&edit.local)) {
                saved.push(edit.remote.clone());
            }
        }
        for remote in saved {
            self.ask(remote, window, cx);
        }
    }

    /// Ask the remote what it holds now, then ask the person.
    fn ask(&mut self, remote: Location, window: &mut Window, cx: &mut Context<Self>) {
        let Some(edit) = self.edit_mut(&remote) else { return };
        edit.phase = Phase::Asking;
        let core = Core::get(cx).clone();
        let (engine, asked) = (core.engine.clone(), remote.clone());
        let work = core.spawn(async move {
            let backend = engine.backend(&asked.remote).await?;
            ls_vfs::stat_opt(backend.as_ref(), &asked.path).await
        });
        cx.spawn_in(window, async move |this, cx| {
            let found = match work.await {
                Ok(Ok(entry)) => Ok(entry),
                Ok(Err(e)) => Err(e.message),
                Err(e) => Err(e.to_string()),
            };
            let _ = this.update_in(cx, |this, window, cx| {
                let Some(edit) = this.edit_mut(&remote) else { return };
                let now = RemoteNow::of(edit.pin.as_ref(), found);
                let lines = upload_question(&remote, &now, edit.failure.as_deref());
                open_upload_question(cx.entity().downgrade(), remote, lines, now.needs_care(), window, cx);
            });
        })
        .detach();
        cx.notify();
    }

    /// The answer to the question after a save.
    pub fn answer(
        &mut self,
        remote: &Location,
        upload: bool,
        finish: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(edit) = self.edits.iter_mut().find(|e| e.remote == *remote && e.phase == Phase::Asking) else {
            return;
        };
        let name = remote.name().to_string();
        let now = stamp(&edit.local);
        edit.pending = None;
        edit.failure = None;
        if !upload {
            // Not asked again until the copy is saved again.
            edit.seen = now;
            edit.phase = Phase::Watching;
            if finish && let Some(edit) = self.forget(remote) {
                window.push_notification(
                    Notification::info(format!(
                        "“{name}” is not watched any more, and nothing was uploaded. The copy with your changes stays at {} for a week.",
                        edit.local.display()
                    )),
                    cx,
                );
            }
            cx.notify();
            return;
        }
        let source = match (now, LocalBackend::vpath_for(&edit.local)) {
            (Some(_), Ok(path)) => Location::local(path),
            _ => {
                self.forget(remote);
                report_problem(
                    format!("“{name}” was not uploaded: its copy on this computer is gone. Open it again to edit it."),
                    cx,
                );
                cx.notify();
                return;
            }
        };
        edit.phase = Phase::Uploading;
        edit.uploading = now;
        edit.finish = finish;
        let mut spec = JobSpec::copy(vec![source], Dest::Exact(remote.clone()));
        spec.label = format!("Upload the edited {name}");
        spec.options = job_options(cx);
        let core = Core::get(cx).clone();
        let session = core.session.clone();
        let submitted = core.spawn(async move { session.submit(spec).await });
        let remote = remote.clone();
        cx.spawn_in(window, async move |this, cx| {
            let id = match submitted.await {
                Ok(Ok(id)) => Ok(id),
                Ok(Err(e)) => Err(e.message),
                Err(e) => Err(e.to_string()),
            };
            let _ = this.update_in(cx, |this, window, cx| match id {
                Ok(id) => this.follow(&remote, id, window, cx),
                Err(e) => {
                    if let Some(edit) = this.edit_mut(&remote) {
                        edit.phase = Phase::Watching;
                        edit.uploading = None;
                        edit.failure = Some(e.clone());
                    }
                    report_problem(format!("“{}” was not uploaded: {e}", remote.name()), cx);
                }
            });
        })
        .detach();
        cx.notify();
    }
}

// ---------------------------------------------------------------------------
// The question after a save
// ---------------------------------------------------------------------------

struct UploadBody {
    edits: WeakEntity<Edits>,
    remote: Location,
    lines: Vec<SharedString>,
    finish: bool,
    careful: bool,
    keep_focus: FocusHandle,
    upload_focus: FocusHandle,
    dialog: Rc<Cell<Option<DialogId>>>,
}

impl UploadBody {
    fn answer(&mut self, upload: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(id) = self.dialog.get() {
            window.close_dialog_by_id(id, cx);
        }
        // Escape and "Not now" leave the file as it is: finishing takes the tick and a button.
        let (remote, finish) = (self.remote.clone(), self.finish);
        let _ = self.edits.update(cx, |edits, cx| edits.answer(&remote, upload, finish, window, cx));
    }
}

impl Render for UploadBody {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut upload = Button::new("edit-upload").label("Upload").track_focus(&self.upload_focus);
        upload = if self.careful { upload.danger() } else { upload.primary() };
        v_flex()
            .key_context(keys::DIALOG)
            .on_action(cx.listener(|this, _: &DialogCancel, window, cx| {
                this.finish = false;
                this.answer(false, window, cx)
            }))
            .gap_3()
            .children(
                self.lines.iter().enumerate().map(|(n, line)| {
                    crate::ui::text(SharedString::from(format!("edit-text-{n}")), line.clone()).text_sm()
                }),
            )
            .child(
                Checkbox::new("edit-finish")
                    .label("Finish editing: stop watching this file")
                    .checked(self.finish)
                    .on_change(cx.listener(|this, on: &bool, _, cx| {
                        this.finish = *on;
                        cx.notify();
                    })),
            )
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("edit-keep")
                            .label("Do not upload")
                            .track_focus(&self.keep_focus)
                            .on_click(cx.listener(|this, _, window, cx| this.answer(false, window, cx))),
                    )
                    .child(upload.on_click(cx.listener(|this, _, window, cx| this.answer(true, window, cx)))),
            )
    }
}

/// UI-17: the keyboard starts on Upload, unless uploading would replace something
/// the person has not seen (`careful`); then it starts on the answer that changes nothing.
fn open_upload_question(
    edits: WeakEntity<Edits>,
    remote: Location,
    lines: Vec<String>,
    careful: bool,
    window: &mut Window,
    cx: &mut App,
) {
    let title = SharedString::from(format!("“{}” was changed", remote.name()));
    let dialog = Rc::new(Cell::new(None));
    let (keep_focus, upload_focus) = (cx.focus_handle(), cx.focus_handle());
    let first_focus = if careful { keep_focus.clone() } else { upload_focus.clone() };
    let body = cx.new(|_| UploadBody {
        edits,
        remote,
        lines: lines.into_iter().map(Into::into).collect(),
        finish: false,
        careful,
        keep_focus,
        upload_focus,
        dialog: dialog.clone(),
    });
    let first = Cell::new(true);
    let id = window.open_dialog(cx, move |d, window, cx| {
        if first.replace(false) {
            first_focus.focus(window, cx);
        }
        d.title(title.clone()).overlay_closable(false).keyboard(false).close_button(false).child(body.clone())
    });
    dialog.set(Some(id));
}

#[cfg(test)]
mod tests {
    use super::*;
    use ls_vfs::VPath;

    fn on(remote: &str, path: &str) -> Location {
        Location::new(remote, VPath::parse(path).unwrap())
    }

    #[test]
    fn a_copy_is_asked_about_once_it_has_stopped_changing() {
        let at = |secs: u64, len: u64| {
            Some(Stamp { modified: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(secs)), len })
        };
        let seen = at(10, 5);
        let mut pending = None;
        // Untouched: nothing to ask, however often it is looked at.
        assert!(!settled(seen, &mut pending, at(10, 5)));
        // Saved: seen once, asked at the next look if it is still the same…
        assert!(!settled(seen, &mut pending, at(20, 9)));
        assert!(settled(seen, &mut pending, at(20, 9)));
        // …but a program that is still writing is waited for.
        let mut pending = None;
        assert!(!settled(seen, &mut pending, at(20, 2)));
        assert!(!settled(seen, &mut pending, at(21, 9)));
        assert!(settled(seen, &mut pending, at(21, 9)));
        // Missing for a moment (saved by replacing the file): not a change, and the wait starts again.
        let mut pending = at(20, 9);
        assert!(!settled(seen, &mut pending, None));
        assert_eq!(pending, None);
        // Same time, other size is a change too.
        let mut pending = at(10, 6);
        assert!(settled(seen, &mut pending, at(10, 6)));
    }

    #[test]
    fn copies_keep_their_name_and_do_not_meet() {
        let dir = Path::new("cache");
        let a = cache_path(dir, &on("media", "site/index.html"));
        let b = cache_path(dir, &on("media", "old/index.html"));
        let c = cache_path(dir, &on("backup", "site/index.html"));
        for p in [&a, &b, &c] {
            assert_eq!(p.file_name().unwrap(), "index.html");
            assert_eq!(p.parent().unwrap().parent().unwrap(), dir);
        }
        assert!(a != b && a != c && b != c);
        assert_eq!(a, cache_path(dir, &on("media", "site/index.html")), "the same file has the same place");

        assert_eq!(safe_name("notes.txt"), "notes.txt");
        assert_eq!(safe_name("what?:<now>.txt"), "what___now_.txt");
        assert_eq!(safe_name("report. "), "report");
        assert_eq!(safe_name("nul.txt"), "_nul.txt");
        assert_eq!(safe_name("COM1"), "_COM1");
        assert_eq!(safe_name("COM10.log"), "COM10.log");
        assert_eq!(safe_name("..."), "file");
    }

    #[test]
    fn programs_and_very_large_files_are_asked_about_first() {
        assert!(runs_when_opened("setup.EXE", "windows") && runs_when_opened("run.js", "windows"));
        assert!(!runs_when_opened("run.js", "linux") && !runs_when_opened("setup.exe", "linux"));
        assert!(runs_when_opened("tool.desktop", "linux") && runs_when_opened("install.command", "macos"));
        assert!(!runs_when_opened("README", "windows") && !runs_when_opened("notes.txt", "windows"));

        assert_eq!(open_warning("notes.txt", 4096, "linux"), None);
        let (text, careful) = open_warning("setup.exe", 10, "windows").unwrap();
        assert!(text.contains("may run it") && careful, "{text}");
        let (text, careful) = open_warning("reel.mov", 3 << 30, "linux").unwrap();
        assert!(text.contains("3.0 GiB") && !careful, "{text}");
    }

    #[test]
    fn the_question_says_what_uploading_would_replace() {
        let at = on("media", "site/index.html");
        let fetched = Entry::file(at.path.clone(), 100).with_mtime(Some(1_000));
        let pin = VersionPin::from_entry(&fetched);

        let same = RemoteNow::of(Some(&pin), Ok(Some(fetched.clone())));
        assert_eq!(same, RemoteNow::Same);
        let text = upload_question(&at, &same, None);
        assert_eq!(text[0], "You saved changes to “index.html”, which was opened from media:site/index.html.");
        assert_eq!(text[1], "Upload it to media? It replaces the file there.");
        assert!(!same.needs_care());

        let other = Entry::file(at.path.clone(), 250).with_mtime(Some(9_000));
        let changed = RemoteNow::of(Some(&pin), Ok(Some(other.clone())));
        assert_eq!(changed, RemoteNow::Changed { size: 250, mtime_ms: Some(9_000) });
        let text = upload_question(&at, &changed, None).join("\n");
        assert!(text.contains("has also changed since you opened it (now 250 bytes, changed "), "{text}");
        assert!(changed.needs_care());

        // Nothing to compare with yet (right after an upload): not called a change.
        assert_eq!(RemoteNow::of(None, Ok(Some(other))), RemoteNow::Same);
        let gone = RemoteNow::of(Some(&pin), Ok(None));
        assert!(upload_question(&at, &gone, None)[1].contains("no longer on media"));
        let unknown = RemoteNow::of(Some(&pin), Err("timed out".into()));
        assert!(unknown.needs_care());
        let text = upload_question(&at, &unknown, Some("no space left"));
        assert_eq!(text[1], "The last upload did not finish: no space left");
        assert!(text[2].contains("could not be asked") && text[2].contains("timed out"), "{}", text[2]);
    }

    #[test]
    fn old_copies_are_swept_and_recent_ones_stay() {
        let dir = tempfile::tempdir().unwrap();
        for folder in ["old", "recent"] {
            std::fs::create_dir(dir.path().join(folder)).unwrap();
            std::fs::write(dir.path().join(folder).join("a.txt"), b"x").unwrap();
        }
        let now = SystemTime::now();
        assert_eq!(sweep(dir.path(), KEEP, now), 0, "nothing is old yet");
        assert_eq!(sweep(dir.path(), KEEP, now + KEEP + Duration::from_secs(60)), 2);
        assert!(!dir.path().join("old").exists());
        assert_eq!(sweep(&dir.path().join("missing"), KEEP, now), 0);
    }
}
