//! The Files page: two panes side by side, and the transfers between them.

pub mod edit;
pub mod extras;
pub mod model;
pub mod pane;
pub mod places;
pub mod table;
pub mod tools;

use crate::bridge::{Core, Shared};
use crate::dialogs::{self, TextPrompt};
use crate::queue::{QueueEvent, SharedQueue};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, EntityId, Global, InteractiveElement as _, IntoElement, ParentElement as _,
    Render, Role, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Window, div,
};
use ls_config::{Bookmark, Place};
use ls_engine::{Dest, JobSpec, Location};
use pane::{FilePane, PaneEvent, TabAction};
use std::collections::VecDeque;
use table::Side;
use tools::{MAX_TABS, SavedSide, SavedTabs};

/// Keyboard shortcuts of the whole app, the file lists included (UI-2, UI-17).
pub fn init(cx: &mut App) {
    crate::keys::init(cx);
}

/// What Ctrl+C or Ctrl+X in a file list put aside, for Ctrl+V in a file list (UI-2).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FileClipboard {
    pub sources: Vec<Location>,
    /// Pasting moves instead of copying.
    pub cut: bool,
    /// The text that was put on the system clipboard at the same time. When the
    /// system clipboard holds something else, the person copied elsewhere since.
    pub text: String,
}

impl Global for FileClipboard {}

/// What Ctrl+V does, given the app's own clipboard and what the system clipboard holds.
#[derive(Debug, Clone, PartialEq)]
pub enum Paste {
    /// Files copied or cut in a file list of this app.
    Own {
        sources: Vec<Location>,
        cut: bool,
    },
    /// Files copied in the system's file manager.
    FromSystem(Vec<std::path::PathBuf>),
    Nothing,
}

pub fn what_to_paste(
    own: Option<&FileClipboard>,
    system_text: Option<&str>,
    system_paths: &[std::path::PathBuf],
) -> Paste {
    // Files on the system clipboard were copied after ours: our own copy puts only text there.
    if !system_paths.is_empty() {
        return Paste::FromSystem(system_paths.to_vec());
    }
    match own {
        Some(own) if !own.sources.is_empty() && system_text == Some(own.text.as_str()) => {
            Paste::Own { sources: own.sources.clone(), cut: own.cut }
        }
        _ => Paste::Nothing,
    }
}

/// Files of this computer as places the engine understands. Paths that cannot be expressed are left out.
pub fn local_locations(paths: &[std::path::PathBuf]) -> Vec<Location> {
    paths.iter().filter_map(|p| ls_backends::LocalBackend::vpath_for(p).ok()).map(Location::local).collect()
}

/// Copy or move `sources` into the folder `dest`, or say why that cannot work.
pub fn transfer_into(sources: Vec<Location>, dest: Location, move_: bool, cx: &mut App) -> bool {
    if let Some(problem) = transfer_problem(&sources, &dest, move_) {
        report_problem(problem, cx);
        return false;
    }
    let dest = Dest::Into(dest);
    submit_job(if move_ { JobSpec::mv(sources, dest) } else { JobSpec::copy(sources, dest) }, cx);
    true
}

/// Show a problem as a notification in the window.
pub fn report_problem(text: impl Into<String>, cx: &mut App) {
    let text = text.into();
    SharedQueue::get(cx).update(cx, |_, cx| cx.emit(QueueEvent::Problem(text)));
}

/// Hand a job to the queue, using the saved transfer settings for anything the job does not say itself.
pub fn submit_job(spec: JobSpec, cx: &mut App) {
    submit_job_in(spec, vec![], cx);
}

/// The folders a prepared batch changes. The engine keeps the actions of a
/// batch apart from the job, so the job alone does not say where it worked.
#[derive(Default)]
pub struct BatchFolders(std::collections::HashMap<ls_engine::JobId, Vec<Location>>);

impl Global for BatchFolders {}

/// Like [`submit_job`], for a batch: `folders` are read again when it has finished.
pub fn submit_job_in(mut spec: JobSpec, folders: Vec<Location>, cx: &mut App) {
    let defaults = ls_remotes::job_options(&Shared::get(cx).read(cx).settings);
    let (permanent_delete, assume_yes) = (spec.options.permanent_delete, spec.options.assume_yes);
    spec.options = ls_engine::JobOptions { permanent_delete, assume_yes, ..defaults };
    let core = crate::bridge::Core::get(cx).clone();
    let session = core.session.clone();
    let submitted = core.spawn(async move { session.submit(spec).await });
    cx.spawn(async move |cx| match submitted.await {
        Ok(Err(e)) => cx.update(|cx| report_problem(format!("The job could not be queued: {}", e.message), cx)),
        Ok(Ok(id)) if !folders.is_empty() => cx.update(|cx| {
            let queue = SharedQueue::get(cx);
            // A short batch can be done before its number is known here.
            if queue.read(cx).state.job(id).is_some_and(|j| j.state.is_finished()) {
                queue.update(cx, |_, cx| cx.emit(QueueEvent::FoldersChanged(folders)));
            } else {
                cx.default_global::<BatchFolders>().0.insert(id, folders);
            }
        }),
        _ => {}
    })
    .detach();
}

/// Why a copy or move between the panes cannot start, if it cannot.
pub fn transfer_problem(sources: &[Location], dest: &Location, move_: bool) -> Option<String> {
    let verb = if move_ { "move" } else { "copy" };
    if sources.is_empty() {
        return Some(format!("Select what to {verb} first."));
    }
    if dest.is_local() && dest.path.is_root() && cfg!(windows) {
        return Some(format!("Open a drive or folder on the other side first: that is where the {verb} goes."));
    }
    if sources.iter().any(|s| s.parent().as_ref() == Some(dest)) {
        return Some(format!(
            "Both sides show the same folder. Open the destination folder on the other side, then {verb} again."
        ));
    }
    if let Some(inside) = sources.iter().find(|s| s.remote == dest.remote && dest.path.starts_with(&s.path)) {
        return Some(format!("“{}” cannot be put inside itself.", inside.name()));
    }
    None
}

/// The tabs of one side (UI-1). Each tab is a whole pane, so it keeps its own
/// folder, selection, sort order and scroll position.
struct TabSet {
    tabs: Vec<Entity<FilePane>>,
    active: usize,
}

/// UI-4: the way one side still has to go to be where the other one is.
struct Follow {
    side: Side,
    /// The folder the names start from, once it is known.
    from: Option<Location>,
    /// Folders to go into, one inside the other. They wait while the side is being read.
    names: VecDeque<SharedString>,
    /// The first of `names` does not exist: the person is asked, or it is being created.
    creating: bool,
}

pub struct FilesPage {
    sides: [TabSet; 2],
    /// The list the keyboard was last in.
    active: Side,
    /// UI-4: opening a folder on one side opens the folder of the same name on the other.
    browse_together: bool,
    /// Where the other side still has to go.
    follow: Option<Follow>,
    /// Changes when `follow` is dropped, so that a late answer about it is recognised.
    follow_id: u64,
    /// UI-4: rows are marked against the other side.
    compare: bool,
    /// The last thing the page had to say (why browsing together switched itself off, for one).
    message: Option<SharedString>,
    pane_subscriptions: Vec<(EntityId, Subscription)>,
    _subscriptions: Vec<Subscription>,
}

fn side_ix(side: Side) -> usize {
    match side {
        Side::Left => 0,
        Side::Right => 1,
    }
}

/// What a tab is called: the folder's name, or the place when it shows the top.
pub fn tab_title(location: &Location) -> String {
    let name = location.name();
    if name.is_empty() { model::place_label(location) } else { name.to_string() }
}

impl FilesPage {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let saved = SavedTabs::load(&Core::get(cx).paths);
        let queue = SharedQueue::get(cx);
        let state = Shared::get(cx);
        let subscriptions = vec![
            // What a finished job changed is read again.
            cx.subscribe(&queue, |this, _, event: &QueueEvent, cx| {
                let batch = match event {
                    QueueEvent::JobFinished(job) => {
                        cx.default_global::<BatchFolders>().0.remove(&job.id).unwrap_or_default()
                    }
                    QueueEvent::FoldersChanged(folders) => folders.clone(),
                    QueueEvent::TreesChanged(roots) => {
                        for pane in this.all_panes() {
                            let here = pane.read(cx).location();
                            if roots.iter().any(|r| r.remote == here.remote && here.path.starts_with(&r.path)) {
                                pane.update(cx, |pane, cx| pane.refresh(cx));
                            }
                        }
                        return;
                    }
                    _ => return,
                };
                for pane in this.all_panes() {
                    let here = pane.read(cx).location();
                    let touched = batch.contains(here)
                        || matches!(event, QueueEvent::JobFinished(job) if model::job_touches(job, here));
                    if touched {
                        pane.update(cx, |pane, cx| pane.refresh(cx));
                    }
                }
            }),
            cx.observe(&state, |this, state, cx| {
                let show = state.read(cx).settings.ui.show_hidden;
                for pane in this.all_panes() {
                    pane.update(cx, |pane, cx| pane.apply_show_hidden(show, cx));
                }
            }),
        ];
        let mut this = Self {
            sides: [TabSet { tabs: vec![], active: 0 }, TabSet { tabs: vec![], active: 0 }],
            active: Side::Left,
            browse_together: false,
            follow: None,
            follow_id: 0,
            compare: false,
            message: None,
            pane_subscriptions: vec![],
            _subscriptions: subscriptions,
        };
        for (side, kept) in [(Side::Left, saved.left), (Side::Right, saved.right)] {
            let locations = if kept.tabs.is_empty() { vec![model::home_location()] } else { kept.tabs };
            for location in locations {
                // Only the tab that is shown is read now; the others when they are first opened.
                let pane = cx.new(|cx| FilePane::new_waiting(side, location, window, cx));
                this.adopt(side, pane, None, window, cx);
            }
            let set = &mut this.sides[side_ix(side)];
            set.active = kept.active.min(set.tabs.len() - 1);
            set.tabs[set.active].update(cx, |pane, cx| pane.ensure_loaded(cx));
        }
        this
    }

    fn all_panes(&self) -> Vec<Entity<FilePane>> {
        self.sides.iter().flat_map(|s| s.tabs.iter().cloned()).collect()
    }

    /// Take a pane as a tab of `side`, after the tab at `after` or at the end.
    fn adopt(
        &mut self,
        side: Side,
        pane: Entity<FilePane>,
        after: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> usize {
        let subscription = cx.subscribe_in(&pane, window, move |this, pane, event: &PaneEvent, window, cx| {
            this.on_pane_event(side, pane, event, window, cx)
        });
        self.pane_subscriptions.push((pane.entity_id(), subscription));
        let set = &mut self.sides[side_ix(side)];
        let at = after.map_or(set.tabs.len(), |a| (a + 1).min(set.tabs.len()));
        set.tabs.insert(at, pane);
        at
    }

    /// Put the keyboard in a file list: the given one, or the one it was last in.
    pub fn focus_pane(&mut self, side: Option<Side>, window: &mut Window, cx: &mut Context<Self>) {
        let side = side.unwrap_or(self.active);
        self.active = side;
        self.pane(side).update(cx, |pane, cx| pane.focus_list(window, cx));
    }

    pub fn active_side(&self) -> Side {
        self.active
    }

    /// The pane of the tab that is shown on `side`.
    pub fn pane(&self, side: Side) -> &Entity<FilePane> {
        let set = &self.sides[side_ix(side)];
        &set.tabs[set.active]
    }

    // ----- tabs (UI-1) -------------------------------------------------------

    pub fn tab_count(&self, side: Side) -> usize {
        self.sides[side_ix(side)].tabs.len()
    }

    pub fn active_tab(&self, side: Side) -> usize {
        self.sides[side_ix(side)].active
    }

    pub fn tab_locations(&self, side: Side, cx: &App) -> Vec<Location> {
        self.sides[side_ix(side)].tabs.iter().map(|p| p.read(cx).location().clone()).collect()
    }

    /// Open the folder shown on `side` in a new tab beside the current one, and show it.
    pub fn new_tab(&mut self, side: Side, window: &mut Window, cx: &mut Context<Self>) {
        if self.tab_count(side) >= MAX_TABS {
            self.say(format!("A side can have {MAX_TABS} tabs. Close one to open another."), cx);
            return;
        }
        let location = self.pane(side).read(cx).location().clone();
        let pane = cx.new(|cx| FilePane::new(side, location, window, cx));
        let at = self.adopt(side, pane, Some(self.active_tab(side)), window, cx);
        self.show_tab(side, at, window, cx);
    }

    /// Close a tab. The last tab of a side stays.
    pub fn close_tab(&mut self, side: Side, tab: usize, window: &mut Window, cx: &mut Context<Self>) {
        let had_keyboard = self.pane(side).read(cx).list_has_focus(window, cx);
        let set = &mut self.sides[side_ix(side)];
        if set.tabs.len() <= 1 || tab >= set.tabs.len() {
            self.say("The last tab of a side stays open.", cx);
            return;
        }
        let closed = set.tabs.remove(tab);
        let id = closed.entity_id();
        self.pane_subscriptions.retain(|(pane, _)| *pane != id);
        let set = &mut self.sides[side_ix(side)];
        if set.active > tab || set.active >= set.tabs.len() {
            set.active -= 1;
        }
        let now = set.active;
        self.show_tab(side, now, window, cx);
        if had_keyboard {
            self.focus_pane(Some(side), window, cx);
        }
    }

    pub fn show_tab(&mut self, side: Side, tab: usize, window: &mut Window, cx: &mut Context<Self>) {
        let had_keyboard = self.pane(side).read(cx).list_has_focus(window, cx);
        let set = &mut self.sides[side_ix(side)];
        if tab >= set.tabs.len() {
            return;
        }
        set.active = tab;
        set.tabs[tab].update(cx, |pane, cx| pane.ensure_loaded(cx));
        self.forget_follow();
        if had_keyboard {
            self.focus_pane(Some(side), window, cx);
        }
        self.compare_again(cx);
        self.save_tabs(cx);
        cx.notify();
    }

    fn step_tab(&mut self, side: Side, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let (count, active) = (self.tab_count(side), self.active_tab(side));
        if count > 1 {
            let next = if forward { (active + 1) % count } else { (active + count - 1) % count };
            self.show_tab(side, next, window, cx);
            self.focus_pane(Some(side), window, cx);
        }
    }

    fn saved(&self, cx: &App) -> SavedTabs {
        let side = |side: Side| SavedSide { tabs: self.tab_locations(side, cx), active: self.active_tab(side) };
        SavedTabs { left: side(Side::Left), right: side(Side::Right) }
    }

    fn save_tabs(&mut self, cx: &mut Context<Self>) {
        if let Err(e) = self.saved(cx).save(&Core::get(cx).paths) {
            crate::log::error("files", None, &format!("the open tabs could not be saved: {e}"));
        }
    }

    // ----- browsing together and comparing (UI-4) ------------------------------

    pub fn browsing_together(&self) -> bool {
        self.browse_together
    }

    pub fn comparing(&self) -> bool {
        self.compare
    }

    pub fn message(&self) -> Option<&str> {
        self.message.as_deref()
    }

    fn say(&mut self, text: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.message = Some(text.into());
        cx.notify();
    }

    pub fn set_browse_together(&mut self, on: bool, cx: &mut Context<Self>) {
        self.browse_together = on;
        self.forget_follow();
        self.message = on.then(|| {
            "Browsing together is on: opening a folder, or going up, on one side does the same on the other.".into()
        });
        cx.notify();
    }

    pub fn set_compare(&mut self, on: bool, cx: &mut Context<Self>) {
        self.compare = on;
        self.message = on.then(|| {
            "Differences are marked in words beside the names: only here, newer here, older here, size differs.".into()
        });
        self.compare_again(cx);
        cx.notify();
    }

    /// Mark the rows of both sides against each other, or take the marks away.
    fn compare_again(&mut self, cx: &mut Context<Self>) {
        let (left, right) = (self.pane(Side::Left).clone(), self.pane(Side::Right).clone());
        // While a side is being read its rows are incomplete: no marks rather than wrong ones.
        let ready = self.compare && !left.read(cx).is_loading() && !right.read(cx).is_loading();
        let (of_left, of_right) = if ready {
            (Some(left.read(cx).other_side(cx)), Some(right.read(cx).other_side(cx)))
        } else {
            (None, None)
        };
        left.update(cx, |pane, cx| pane.set_compare(of_right, cx));
        right.update(cx, |pane, cx| pane.set_compare(of_left, cx));
    }

    fn stop_browsing_together(&mut self, why: String, cx: &mut Context<Self>) {
        self.browse_together = false;
        self.forget_follow();
        crate::log::info("files", None, &format!("browsing together switched off: {why}"));
        self.say(format!("Browsing together was switched off: {why}"), cx);
    }

    /// Forget where the other side still had to go. A folder that is being created is not opened any more.
    fn forget_follow(&mut self) {
        self.follow = None;
        self.follow_id += 1;
    }

    /// The other side goes into the folder called `name` too, as soon as it can.
    fn follow_into(&mut self, follower: Side, name: &SharedString, window: &mut Window, cx: &mut Context<Self>) {
        if self.follow.as_ref().is_some_and(|f| f.side != follower) {
            self.forget_follow();
        }
        let from = self.pane(follower).read(cx).known_location().cloned();
        let follow =
            self.follow.get_or_insert_with(|| Follow { side: follower, from, names: VecDeque::new(), creating: false });
        follow.names.push_back(name.clone());
        self.continue_follow(window, cx);
    }

    /// The next step of the side that follows: open the folder, or ask to create it when there is none.
    fn continue_follow(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(follow) = &self.follow else { return };
        let side = follow.side;
        let pane = self.pane(side).clone();
        if follow.creating || pane.read(cx).is_loading() {
            return;
        }
        // The person took this side elsewhere in the meantime.
        if follow.from.as_ref().is_some_and(|from| from != pane.read(cx).location()) {
            self.forget_follow();
            return;
        }
        let Some(name) = follow.names.front().cloned() else {
            self.forget_follow();
            return;
        };
        if pane.read(cx).error().is_some() {
            self.stop_browsing_together(format!("the folder on the {} side could not be read.", side.id()), cx);
            return;
        }
        match pane.read(cx).folder_named(&name, cx) {
            Some(folder) => self.follow_to(folder, window, cx),
            None => self.ask_to_create(side, name, window, cx),
        }
    }

    /// The side that follows opens `folder`, which is the next one on its way.
    fn follow_to(&mut self, folder: Location, window: &mut Window, cx: &mut Context<Self>) {
        let Some(follow) = &mut self.follow else { return };
        follow.names.pop_front();
        follow.from = Some(folder.clone());
        let side = follow.side;
        if follow.names.is_empty() {
            self.forget_follow();
        }
        self.pane(side).clone().update(cx, |pane, cx| pane.navigate(folder, window, cx));
    }

    /// The side that follows has no folder called `name`: create it, or stop browsing together.
    fn ask_to_create(&mut self, side: Side, name: SharedString, window: &mut Window, cx: &mut Context<Self>) {
        let parent = self.pane(side).read(cx).location().clone();
        let target = match model::folder_to_create(&parent, &name) {
            Ok(target) => target,
            Err(why) => {
                self.stop_browsing_together(
                    format!(
                        "the {} side has no folder called “{name}”, and it cannot be created there. {why}",
                        side.id()
                    ),
                    cx,
                );
                return;
            }
        };
        if let Some(follow) = &mut self.follow {
            follow.creating = true;
        }
        let id = self.follow_id;
        let question = dialogs::Confirm {
            title: format!("Create “{name}” on the {} side?", side.id()).into(),
            description: format!(
                "There is no folder called “{name}” in {}. Create it to go on browsing together. Cancel switches browsing together off, and the {} side stays where it is.",
                model::display_path(&parent),
                side.id()
            )
            .into(),
            ok_label: "Create folder".into(),
            danger: false,
        };
        let (page, cancelled_page) = (cx.entity().downgrade(), cx.entity().downgrade());
        let missing = name.clone();
        dialogs::confirm_or(
            question,
            window,
            cx,
            move |window, cx| {
                let core = Core::get(cx).clone();
                let engine = core.engine.clone();
                let asked = target.clone();
                let made = core.spawn(async move {
                    let backend = engine.backend(&asked.remote).await?;
                    backend.mkdir(&asked.path).await
                });
                let (page, name, target) = (page.clone(), name.clone(), target.clone());
                window
                    .spawn(cx, async move |cx| {
                        let made = match made.await {
                            Ok(Ok(())) => Ok(()),
                            Ok(Err(e)) => Err(e.message),
                            Err(e) => Err(e.to_string()),
                        };
                        let _ = page.update_in(cx, |page, window, cx| {
                            page.folder_created(id, side, &name, target, made, window, cx)
                        });
                    })
                    .detach();
            },
            move |_, cx| {
                let _ = cancelled_page.update(cx, |page, cx| {
                    if page.follow_id == id {
                        page.stop_browsing_together(
                            format!(
                                "the {} side has no folder called “{missing}”. Both sides stay where they are.",
                                side.id()
                            ),
                            cx,
                        );
                    }
                });
            },
        );
    }

    /// The answer of the storage after [`Self::ask_to_create`].
    #[allow(clippy::too_many_arguments)]
    fn folder_created(
        &mut self,
        id: u64,
        side: Side,
        name: &SharedString,
        target: Location,
        made: Result<(), String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let parent = target.parent();
        if made.is_ok() {
            // Every tab that shows the folder above lists the new one.
            for pane in self.all_panes() {
                if Some(pane.read(cx).location()) == parent.as_ref() {
                    pane.update(cx, |pane, cx| pane.refresh(cx));
                }
            }
        }
        let still_there = Some(self.pane(side).read(cx).location()) == parent.as_ref();
        if let Err(why) = made {
            crate::log::error("files", None, &format!("creating {target} failed: {why}"));
            let problem = format!("“{name}” could not be created on the {} side: {why}", side.id());
            if self.follow_id == id {
                self.stop_browsing_together(problem, cx);
            } else {
                report_problem(problem, cx);
            }
            return;
        }
        if self.follow_id != id {
            return;
        }
        if !still_there {
            self.forget_follow();
            return;
        }
        let Some(follow) = &mut self.follow else { return };
        follow.creating = false;
        self.say(format!("“{name}” was created on the {} side. Browsing together goes on.", side.id()), cx);
        // The person may have left the folder again before it was created here.
        if self.follow.as_ref().and_then(|f| f.names.front()) == Some(name) {
            self.follow_to(target, window, cx);
        }
    }

    fn on_pane_event(
        &mut self,
        side: Side,
        pane: &Entity<FilePane>,
        event: &PaneEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let shown = self.pane(side) == pane;
        let (sources, dest, move_) = match event {
            // A tab in the background changed: only what is saved and marked can be affected.
            PaneEvent::Moved => {
                self.save_tabs(cx);
                if shown {
                    self.compare_again(cx);
                }
                cx.notify();
                return;
            }
            PaneEvent::Listed => {
                if shown {
                    self.compare_again(cx);
                    if self.follow.as_ref().is_some_and(|f| f.side == side) {
                        self.continue_follow(window, cx);
                    }
                }
                return;
            }
            _ if !shown => return,
            PaneEvent::SwitchPane => {
                self.focus_pane(Some(side.other()), window, cx);
                return;
            }
            PaneEvent::Entered(name) => {
                self.active = side;
                if self.browse_together {
                    self.follow_into(side.other(), name, window, cx);
                }
                return;
            }
            PaneEvent::WentUp => {
                self.active = side;
                if self.browse_together {
                    // The other side has not gone into the folder that was left: now it need not.
                    if let Some(follow) = &mut self.follow
                        && follow.side != side
                        && follow.names.pop_back().is_some()
                    {
                        return;
                    }
                    self.forget_follow();
                    let other = self.pane(side.other()).clone();
                    if !other.update(cx, |pane, cx| pane.go_up_quietly(window, cx)) {
                        self.stop_browsing_together(
                            format!("the {} side is already at the top and cannot go up.", side.other().id()),
                            cx,
                        );
                    }
                }
                return;
            }
            PaneEvent::Tab(action) => {
                self.active = side;
                match action {
                    TabAction::New => {
                        self.new_tab(side, window, cx);
                        self.focus_pane(Some(side), window, cx);
                    }
                    TabAction::Close => {
                        self.close_tab(side, self.active_tab(side), window, cx);
                        self.focus_pane(Some(side), window, cx);
                    }
                    TabAction::Next => self.step_tab(side, true, window, cx),
                    TabAction::Previous => self.step_tab(side, false, window, cx),
                }
                return;
            }
            PaneEvent::BrowseTogether => {
                self.set_browse_together(!self.browse_together, cx);
                return;
            }
            PaneEvent::CompareFolders => {
                self.set_compare(!self.compare, cx);
                return;
            }
            PaneEvent::OpenPair(b) => {
                self.open_bookmark(b, window, cx);
                return;
            }
            PaneEvent::Transfer { move_ } => (
                self.pane(side).read(cx).selected_locations(cx),
                self.pane(side.other()).read(cx).location().clone(),
                *move_,
            ),
            PaneEvent::Dropped { files, move_ } => {
                (files.sources.clone(), self.pane(side).read(cx).location().clone(), *move_)
            }
        };
        self.active = side;
        transfer_into(sources, dest, move_, cx);
    }

    /// Show a bookmark: one folder in the list that was used last, a pair on both sides.
    /// Says whether it leads anywhere.
    pub fn open_bookmark(&mut self, b: &Bookmark, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(target) = places::bookmark_target(b) else { return false };
        match target {
            places::Target::Folder(at) => {
                self.pane(self.active).clone().update(cx, |pane, cx| pane.navigate(at, window, cx))
            }
            places::Target::Pair { left, right } => {
                self.forget_follow();
                for (side, at) in [(Side::Left, left), (Side::Right, right)] {
                    self.pane(side).clone().update(cx, |pane, cx| pane.navigate(at, window, cx));
                }
                // Other folders than the ones that were browsed together until now.
                if self.browse_together != b.together {
                    self.set_browse_together(b.together, cx);
                }
                if b.compare && !self.compare {
                    self.set_compare(true, cx);
                }
            }
        }
        true
    }

    /// Bookmark the folders of both sides under one name.
    fn bookmark_both(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let known = |side: Side| self.pane(side).read(cx).known_location().cloned();
        let (Some(left), Some(right)) = (known(Side::Left), known(Side::Right)) else {
            self.say("Wait until both sides show their folder, then bookmark them.", cx);
            return;
        };
        let mut new = Bookmark {
            name: String::new(),
            remote: right.remote.clone(),
            path: right.path.as_str().into(),
            together: self.browse_together,
            compare: self.compare,
            left: Some(Place { remote: left.remote.clone(), path: left.path.as_str().into() }),
        };
        // The folder on a server says more than the one here.
        let telling = if right.is_local() { &left } else { &right };
        let suggested = Shared::get(cx).read(cx).bookmarks.unique_name(&tab_title(telling));
        new.name = suggested.clone();
        dialogs::open_text_prompt(
            TextPrompt::new("Bookmark both sides", "Add bookmark")
                .description(format!(
                    "{}. Opening it shows both folders again, with “Browse together” and “Mark differences” as they are now.",
                    places::bookmark_place(&new, 60)
                ))
                .placeholder("Name of the bookmark")
                .initial(suggested),
            window,
            cx,
            move |name, _, cx| {
                let new = Bookmark { name, ..new.clone() };
                Shared::get(cx).update(cx, |s, cx| s.edit_bookmarks(cx, |list| list.add_bookmark(new)))
            },
            |_, _| {},
        );
    }

    fn tab_strip(&self, side: Side, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let set = &self.sides[side_ix(side)];
        let count = set.tabs.len();
        let mut strip = h_flex()
            .id(SharedString::from(format!("{}-tabs", side.id())))
            .role(Role::TabList)
            .aria_label(format!("Tabs of the {} side", side.id()))
            .gap_1()
            .px_2()
            .pt_1()
            .flex_wrap();
        for (n, pane) in set.tabs.iter().enumerate() {
            let title = tab_title(pane.read(cx).location());
            let shown = crate::format::shorten(&title, 28);
            let current = n == set.active;
            // The current tab is said in words and shown with a mark, not only by its colour.
            let name = format!("Tab {} of {count}: {title}{}", n + 1, if current { ", shown now" } else { "" });
            strip = strip.child(
                h_flex()
                    .child(
                        Button::new(SharedString::from(format!("{}-tab-{n}", side.id())))
                            .xsmall()
                            .map(|b| if current { b.outline() } else { b.ghost() })
                            .label(if current { format!("▸ {shown}") } else { shown.clone() })
                            .when(shown != title, |b| b.tooltip(title.clone()))
                            .accessibility_label(name)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.show_tab(side, n, window, cx);
                                this.focus_pane(Some(side), window, cx);
                            })),
                    )
                    .child(
                        Button::new(SharedString::from(format!("{}-tab-{n}-close", side.id())))
                            .xsmall()
                            .ghost()
                            .icon(IconName::Close)
                            .accessibility_label(format!("Close tab {}: {title}", n + 1))
                            .tooltip("Close this tab (Ctrl+W)")
                            .disabled(count <= 1)
                            .on_click(cx.listener(move |this, _, window, cx| this.close_tab(side, n, window, cx))),
                    ),
            );
        }
        strip.child(
            Button::new(SharedString::from(format!("{}-tab-new", side.id())))
                .xsmall()
                .ghost()
                .icon(IconName::Plus)
                .accessibility_label(format!("Open a new tab on the {} side", side.id()))
                .tooltip("Open this folder in a new tab (Ctrl+T)")
                .on_click(cx.listener(move |this, _, window, cx| this.new_tab(side, window, cx))),
        )
    }
}

impl Render for FilesPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let border = cx.theme().border;
        let muted = cx.theme().muted_foreground;
        let side = |this: &Self, side: Side, cx: &mut Context<Self>| {
            v_flex()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .child(this.tab_strip(side, cx))
                .child(div().flex_1().min_h_0().child(this.pane(side).clone()))
        };
        crate::ui::region("files-page")
            .flex()
            .flex_col()
            .size_full()
            .child(
                // In a narrow window this takes more than one line.
                h_flex()
                    .flex_wrap()
                    .gap_x_4()
                    .gap_y_1()
                    .px_3()
                    .py_1()
                    .border_b_1()
                    .border_color(border)
                    .child(
                        Checkbox::new("browse-together")
                            .label("Browse together")
                            .checked(self.browse_together)
                            .on_change(cx.listener(|this, on: &bool, _, cx| this.set_browse_together(*on, cx))),
                    )
                    .child(
                        Checkbox::new("compare-folders")
                            .label("Mark differences")
                            .checked(self.compare)
                            .on_change(cx.listener(|this, on: &bool, _, cx| this.set_compare(*on, cx))),
                    )
                    .child(
                        Button::new("bookmark-both")
                            .xsmall()
                            .label("Bookmark both sides…")
                            .tooltip("One bookmark that opens the folders of both sides")
                            .on_click(cx.listener(|this, _, window, cx| this.bookmark_both(window, cx))),
                    )
                    .child(
                        Button::new("share-links")
                            .xsmall()
                            .label("Share links…")
                            .tooltip("The share links made since the app started (Ctrl+Shift+K)")
                            .on_click(|_, window, cx| extras::open_links(None, window, cx)),
                    )
                    .children(self.message.clone().map(|m| {
                        crate::ui::text("files-message", m)
                            .flex_1()
                            .min_w(gpui_kit::px(240.))
                            .text_xs()
                            .text_color(muted)
                    })),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .items_stretch()
                    .child(side(self, Side::Left, cx).border_r_1().border_color(border))
                    .child(side(self, Side::Right, cx)),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ls_vfs::VPath;

    #[test]
    fn paste_takes_the_newest_thing_that_was_copied() {
        let at = |p: &str| Location::local(VPath::parse(p).unwrap());
        let own = FileClipboard { sources: vec![at("a/one.txt")], cut: true, text: "a/one.txt".into() };
        // Our own copy is still what the system clipboard holds.
        assert_eq!(
            what_to_paste(Some(&own), Some("a/one.txt"), &[]),
            Paste::Own { sources: vec![at("a/one.txt")], cut: true }
        );
        // Something else was copied since (text from another program): our files are stale.
        assert_eq!(what_to_paste(Some(&own), Some("a recipe"), &[]), Paste::Nothing);
        assert_eq!(what_to_paste(Some(&own), None, &[]), Paste::Nothing);
        // Files copied in the system's file manager win, and are copied, never moved.
        let system = vec![std::path::PathBuf::from(if cfg!(windows) { "C:\\media\\b.mov" } else { "/media/b.mov" })];
        assert_eq!(what_to_paste(Some(&own), Some("a/one.txt"), &system), Paste::FromSystem(system.clone()));
        assert_eq!(what_to_paste(None, None, &[]), Paste::Nothing);
        assert_eq!(what_to_paste(Some(&FileClipboard::default()), Some(""), &[]), Paste::Nothing);
    }

    #[test]
    fn dropped_paths_become_places_on_this_computer() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("clip one.mov");
        std::fs::write(&file, b"x").unwrap();
        let found = local_locations(&[file.clone(), dir.path().to_path_buf()]);
        assert_eq!(found.len(), 2);
        assert!(found.iter().all(Location::is_local));
        assert_eq!(found[0].name(), "clip one.mov");
        // Dropping onto the folder the files are already in is refused like any other transfer.
        let here = found[1].clone();
        assert!(transfer_problem(&found[..1], &here, false).is_some());
    }

    #[test]
    fn transfers_that_cannot_work_are_refused_with_a_reason() {
        let at = |s: &str| Location::local(VPath::parse(s).unwrap());
        assert!(transfer_problem(&[], &at("C:/b"), false).unwrap().contains("Select what to copy"));
        assert!(transfer_problem(&[at("C:/a/x")], &at("C:/a"), true).unwrap().contains("same folder"));
        assert!(transfer_problem(&[at("C:/a")], &at("C:/a/inner"), false).unwrap().contains("inside itself"));
        assert_eq!(transfer_problem(&[at("C:/a/x")], &at("C:/b"), false), None);
        // The same path on another storage is a different place.
        assert_eq!(
            transfer_problem(&[at("C:/a")], &Location::new("media", VPath::parse("C:/a/inner").unwrap()), false),
            None
        );
        if cfg!(windows) {
            assert!(
                transfer_problem(&[at("C:/a/x")], &Location::local(VPath::root()), false)
                    .unwrap()
                    .contains("Open a drive")
            );
        }
    }
}
