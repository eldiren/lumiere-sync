//! One side of the file browser.

use super::model::{self, Listing, Row, Selection, delete_prompt, display_path, parse_typed_path};
use super::places;
use super::table::{DraggedFiles, FileTable, Side, file_menu, sync_cursor};
use super::{FileClipboard, Paste, local_locations, report_problem, submit_job, transfer_into, what_to_paste};
use crate::bridge::{Core, Shared};
use crate::dialogs::{self, TextPrompt};
use crate::format::{human, items};
use crate::keys::{
    self, BookmarkFolder, ChoosePlace, CopyAcross, CopyFiles, CopyPath, CutFiles, Delete, DeletePermanently, FocusPath,
    GoUp, MoveAcross, NewFolder, OpenSelected, PasteFiles, Properties, Refresh, Rename, SelectAll, ShareLink,
    SwitchPane, ToggleHidden,
};
use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::table::{DataTable, TableEvent, TableState};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Sizable as _, StyledExt as _, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::{
    App, AppContext as _, ClickEvent, ClipboardEntry, ClipboardItem, Context, Entity, EventEmitter, ExternalPaths,
    FocusHandle, Focusable as _, InteractiveElement as _, IntoElement, KeyDownEvent, ParentElement, Render,
    SharedString, Styled as _, Subscription, Task, Window, div,
};
use ls_engine::{Dest, JobSpec, Location};
use ls_vfs::VPath;
use std::time::{Duration, Instant};

/// How often rows found by a listing are handed to the window.
const ROWS_INTERVAL: Duration = Duration::from_millis(200);
/// A pause this long starts a new type-ahead word.
const TYPE_AHEAD_PAUSE: Duration = Duration::from_millis(900);

#[derive(Debug, Clone, PartialEq)]
pub enum PaneEvent {
    /// Copy (or move) the selection to the other pane.
    Transfer {
        move_: bool,
    },
    /// Rows from the other pane were dropped here.
    Dropped {
        files: DraggedFiles,
        move_: bool,
    },
    /// Tab: the keyboard goes to the other pane's list.
    SwitchPane,
    /// The person opened the folder with this name (UI-4: the other pane may follow).
    Entered(SharedString),
    /// The person went to the folder above.
    WentUp,
    /// Another folder is shown (UI-1: the tabs are saved).
    Moved,
    /// The rows changed (UI-4: the comparison is made again).
    Listed,
    /// UI-1.
    Tab(TabAction),
    BrowseTogether,
    CompareFolders,
    /// A bookmark for both sides was chosen.
    OpenPair(ls_config::Bookmark),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabAction {
    New,
    Close,
    Next,
    Previous,
}

#[derive(Debug, Clone, PartialEq)]
enum Load {
    Ready,
    Connecting,
    Reading,
    Failed(SharedString),
}

enum ListMsg {
    Connected { folder: VPath, trash: bool, share_links: bool, share_gives_key: bool },
    Rows(Vec<Row>),
    Done,
    Failed(String),
}

pub struct FilePane {
    /// The folder has not been read yet.
    waiting: bool,
    side: Side,
    location: Location,
    table: Entity<TableState<FileTable>>,
    path_input: Entity<InputState>,
    /// UI-5: what is typed here narrows the list.
    filter_input: Entity<InputState>,
    /// A name to select once the folder has been read (after a search result is opened).
    select_when_listed: Option<SharedString>,
    /// Show the folder the remote starts in, which is known once connected.
    to_start: bool,
    /// The folder became known while no window was at hand: the path field is brought up to date when drawn.
    path_is_old: bool,
    load: Load,
    /// Rows of a refresh, shown only once the whole folder has been read again.
    incoming: Option<Vec<Row>>,
    generation: u64,
    abort: Option<tokio::task::AbortHandle>,
    load_task: Option<Task<()>>,
    /// Whether deleting here goes to a recycle bin. Known once connected.
    trash: bool,
    /// Making a share link hands a key to the provider; say so first.
    share_gives_key: bool,
    path_error: Option<SharedString>,
    typed: String,
    typed_at: Instant,
    /// Alt+Down puts the keyboard on the button that chooses the place.
    places_focus: FocusHandle,
    /// Has the keyboard while the folder is being read and the table is not drawn,
    /// so the keys of the list keep working then.
    list_focus: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<PaneEvent> for FilePane {}

/// The line under the list: how much is there and how much is selected.
pub fn status_line(listing: &Listing, selection: &Selection) -> String {
    let hidden = listing.total().saturating_sub(listing.len() + listing.filtered_out());
    let mut s = if selection.is_empty() {
        items(listing.len())
    } else {
        let bytes: u64 = selection.rows(listing).filter(|r| !r.is_dir()).map(|r| r.size).sum();
        let folders = selection.rows(listing).filter(|r| r.is_dir()).count();
        let mut s = format!("{} of {} selected", selection.len(), listing.len());
        if selection.len() > folders {
            s.push_str(&format!(", {}", human(bytes)));
        }
        s
    };
    if hidden > 0 {
        s.push_str(&format!("  ·  {hidden} hidden"));
    }
    if listing.is_filtered() {
        s.push_str(&format!("  ·  {} left out by the filter", listing.filtered_out()));
    }
    s
}

impl FilePane {
    pub fn new(side: Side, location: Location, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut this = Self::new_waiting(side, location, window, cx);
        this.ensure_loaded(cx);
        this
    }

    /// Read the folder if that has not been done yet (a restored tab is read when it is first shown).
    pub fn ensure_loaded(&mut self, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.waiting) {
            self.start_load(false, cx);
        }
    }

    /// A pane that reads its folder only when `ensure_loaded` is called (UI-1: tabs kept from the last run).
    pub fn new_waiting(side: Side, location: Location, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let show_hidden = Shared::get(cx).read(cx).settings.ui.show_hidden;
        let mut delegate = FileTable::new(side, location.clone());
        delegate.listing.set_show_hidden(show_hidden);
        let table = cx.new(|cx| {
            TableState::new(delegate, window, cx).select_on_modifier_click(false).col_selectable(false).sortable(true)
        });
        let path_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Type a path, or name:path for a saved remote")
                .default_value(display_path(&location))
        });
        let filter_input = cx.new(|cx| InputState::new(window, cx).placeholder("Filter names (* and ? allowed)"));
        let on_filter = cx.subscribe_in(&filter_input, window, |this, input, event: &InputEvent, window, cx| {
            match event {
                InputEvent::Change => {
                    let text = input.read(cx).value().to_string();
                    this.table.update(cx, |t, cx| {
                        let d = t.delegate_mut();
                        d.listing.set_filter(&text);
                        d.selection.prune(&d.listing);
                        sync_cursor(t, cx);
                        cx.notify();
                    });
                    cx.emit(PaneEvent::Listed);
                    cx.notify();
                }
                // Enter goes to the narrowed list.
                InputEvent::PressEnter { .. } => this.focus_list(window, cx),
                _ => {}
            }
        });
        let on_table = cx.subscribe_in(&table, window, Self::on_table_event);
        let on_table_change = cx.observe(&table, |_, _, cx| cx.notify());
        let on_path = cx.subscribe_in(&path_input, window, |this, _, event: &InputEvent, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.go_to_typed_path(window, cx);
            }
        });
        Self {
            waiting: true,
            side,
            location,
            table,
            path_input,
            filter_input,
            select_when_listed: None,
            to_start: false,
            path_is_old: false,
            load: Load::Ready,
            incoming: None,
            generation: 0,
            abort: None,
            load_task: None,
            trash: false,
            share_gives_key: false,
            path_error: None,
            typed: String::new(),
            typed_at: Instant::now(),
            places_focus: cx.focus_handle(),
            list_focus: cx.focus_handle(),
            _subscriptions: vec![on_table, on_table_change, on_path, on_filter],
        }
    }

    pub fn location(&self) -> &Location {
        &self.location
    }

    /// The folder shown, once it is known: the server says where a remote starts.
    pub fn known_location(&self) -> Option<&Location> {
        (!self.to_start).then_some(&self.location)
    }

    pub fn is_loading(&self) -> bool {
        matches!(self.load, Load::Connecting | Load::Reading)
    }

    pub fn error(&self) -> Option<&str> {
        match &self.load {
            Load::Failed(e) => Some(e),
            _ => None,
        }
    }

    /// Names shown, in order. For tests and the other pane.
    pub fn names(&self, cx: &App) -> Vec<String> {
        self.table.read(cx).delegate().listing.iter().map(|r| r.name.to_string()).collect()
    }

    pub fn selected_names(&self, cx: &App) -> Vec<String> {
        let d = self.table.read(cx).delegate();
        d.selection.rows(&d.listing).map(|r| r.name.to_string()).collect()
    }

    pub fn selected_locations(&self, cx: &App) -> Vec<Location> {
        self.table.read(cx).delegate().selected_locations()
    }

    /// Select rows by name (tests, and after creating something).
    pub fn select_names(&mut self, names: &[&str], cx: &mut Context<Self>) {
        self.table.update(cx, |t, cx| {
            let d = t.delegate_mut();
            d.selection.clear();
            d.cursor = None;
            for (n, name) in names.iter().enumerate() {
                if let Some(ix) = d.listing.index_of(name) {
                    if n == 0 {
                        d.select_only(ix);
                    } else {
                        d.selection.toggle(&d.listing, ix);
                    }
                }
            }
            sync_cursor(t, cx);
            cx.notify();
        });
    }

    // ----- loading ---------------------------------------------------------

    /// Show another folder.
    pub fn navigate(&mut self, location: Location, window: &mut Window, cx: &mut Context<Self>) {
        self.show(location, false, window, cx);
    }

    /// Show a saved remote, in the folder its server starts in.
    pub fn open_remote(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.show(Location::new(name, VPath::root()), true, window, cx);
    }

    fn show(&mut self, location: Location, to_start: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.to_start = to_start;
        self.path_is_old = false;
        self.location = location.clone();
        self.path_error = None;
        self.select_when_listed = None;
        self.waiting = false;
        // Another folder starts unfiltered.
        if !self.filter_input.read(cx).value().is_empty() {
            self.filter_input.update(cx, |input, cx| input.set_value("", window, cx));
        }
        cx.emit(PaneEvent::Moved);
        self.path_input.update(cx, |input, cx| input.set_value(display_path(&location), window, cx));
        self.table.update(cx, |t, cx| {
            let d = t.delegate_mut();
            d.location = location;
            d.listing.set_filter("");
            d.listing.clear();
            d.selection.clear();
            d.cursor = None;
            sync_cursor(t, cx);
            cx.notify();
        });
        self.start_load(false, cx);
    }

    /// Read the folder again, keeping the selection where the names still exist.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.waiting {
            return;
        }
        let keep = self.error().is_none() && !self.is_loading();
        self.start_load(keep, cx);
    }

    fn stop_load(&mut self) {
        self.generation += 1;
        if let Some(abort) = self.abort.take() {
            abort.abort();
        }
        self.load_task = None;
        self.incoming = None;
    }

    /// UI-4: stop waiting for a slow or unreachable server.
    pub fn cancel_load(&mut self, cx: &mut Context<Self>) {
        if self.is_loading() {
            self.stop_load();
            self.load = Load::Failed("Stopped before the folder was read.".into());
            cx.notify();
        }
    }

    fn start_load(&mut self, keep_rows: bool, cx: &mut Context<Self>) {
        self.stop_load();
        if !keep_rows {
            self.table.update(cx, |t, cx| {
                let d = t.delegate_mut();
                d.listing.clear();
                sync_cursor(t, cx);
                cx.notify();
            });
        }
        self.incoming = keep_rows.then(Vec::new);
        self.load = Load::Connecting;
        let generation = self.generation;
        let core = Core::get(cx).clone();
        let engine = core.engine.clone();
        let mut location = self.location.clone();
        let to_start = self.to_start;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let work = core.spawn(async move {
            use futures::StreamExt as _;
            let listed: Result<(), ls_vfs::Error> = async {
                let backend = engine.backend(&location.remote).await?;
                let caps = backend.capabilities();
                if to_start {
                    location.path = backend.start_folder();
                }
                let _ = tx.send(ListMsg::Connected {
                    folder: location.path.clone(),
                    trash: caps.trash,
                    share_links: caps.share_links,
                    share_gives_key: caps.share_gives_key,
                });
                let mut stream = backend.list(&location.path, false);
                let mut pending: Vec<Row> = Vec::new();
                let mut sent = Instant::now();
                while let Some(batch) = stream.next().await {
                    pending.extend(batch?.iter().map(Row::from_entry));
                    if sent.elapsed() >= ROWS_INTERVAL && !pending.is_empty() {
                        let _ = tx.send(ListMsg::Rows(std::mem::take(&mut pending)));
                        sent = Instant::now();
                    }
                }
                let _ = tx.send(ListMsg::Rows(pending));
                let _ = tx.send(ListMsg::Done);
                Ok(())
            }
            .await;
            if let Err(e) = listed {
                crate::log::error("files", None, &format!("listing {location} failed: {}", e.message));
                let _ = tx.send(ListMsg::Failed(e.message));
            }
        });
        self.abort = Some(work.abort_handle());
        self.load_task = Some(cx.spawn(async move |this, cx| {
            while let Some(msg) = rx.recv().await {
                if this.update(cx, |this, cx| this.on_list_msg(generation, msg, cx)).is_err() {
                    break;
                }
            }
        }));
        cx.notify();
    }

    fn on_list_msg(&mut self, generation: u64, msg: ListMsg, cx: &mut Context<Self>) {
        if generation != self.generation {
            return;
        }
        match msg {
            ListMsg::Connected { folder, trash, share_links, share_gives_key } => {
                self.to_start = false;
                if folder != self.location.path {
                    self.location.path = folder;
                    self.path_is_old = true;
                    let location = self.location.clone();
                    self.table.update(cx, |t, _| t.delegate_mut().location = location);
                    cx.emit(PaneEvent::Moved);
                }
                self.trash = trash;
                self.share_gives_key = share_gives_key;
                self.table.update(cx, |t, _| t.delegate_mut().share_links = share_links);
                self.load = Load::Reading;
            }
            ListMsg::Rows(rows) => match self.incoming.as_mut() {
                Some(incoming) => incoming.extend(rows),
                None if rows.is_empty() => {}
                None => self.table.update(cx, |t, cx| {
                    t.delegate_mut().listing.extend(rows);
                    sync_cursor(t, cx);
                    cx.notify();
                }),
            },
            ListMsg::Done => {
                let incoming = self.incoming.take();
                let wanted = self.select_when_listed.take();
                self.table.update(cx, |t, cx| {
                    let d = t.delegate_mut();
                    if let Some(rows) = incoming {
                        d.listing.clear();
                        d.listing.extend(rows);
                    }
                    d.selection.prune(&d.listing);
                    if let Some(ix) = wanted.as_ref().and_then(|name| d.listing.index_of(name)) {
                        d.select_only(ix);
                    }
                    sync_cursor(t, cx);
                    if let Some(ix) = t.delegate().cursor.clone().and_then(|c| t.delegate().listing.index_of(&c)) {
                        t.scroll_to_row(ix, cx);
                    }
                    cx.notify();
                });
                self.load = Load::Ready;
                self.abort = None;
                cx.emit(PaneEvent::Listed);
            }
            ListMsg::Failed(message) => {
                self.incoming = None;
                self.abort = None;
                self.load = Load::Failed(message.into());
            }
        }
        cx.notify();
    }

    // ----- navigation ------------------------------------------------------

    fn go_to_typed_path(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let typed = self.path_input.read(cx).value().to_string();
        if let Some(name) = model::typed_remote(&typed) {
            self.open_remote(name, window, cx);
            return self.table.update(cx, |t, cx| t.focus_handle(cx).focus(window, cx));
        }
        match parse_typed_path(&typed, &self.location) {
            Ok(location) => {
                self.navigate(location, window, cx);
                self.table.update(cx, |t, cx| t.focus_handle(cx).focus(window, cx));
            }
            Err(e) => {
                self.path_error = Some(e.into());
                cx.notify();
            }
        }
    }

    pub fn go_up(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.go_up_quietly(window, cx) {
            cx.emit(PaneEvent::WentUp);
        }
    }

    // ----- bookmarks ---------------------------------------------------------

    fn is_bookmarked(&self, cx: &App) -> bool {
        Shared::get(cx).read(cx).bookmarks.at(&self.location.remote, self.location.path.as_str()).is_some()
    }

    /// Bookmark the folder shown under a name the person chooses, or take its bookmark away.
    pub fn toggle_bookmark(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.to_start {
            // Which folder this is has not been said by the server yet.
            return;
        }
        let state = Shared::get(cx);
        let at = self.location.clone();
        let existing = state.read(cx).bookmarks.at(&at.remote, at.path.as_str()).cloned();
        if let Some(b) = existing {
            let removed = state.update(cx, |s, cx| {
                s.edit_bookmarks(cx, |list| {
                    list.remove_at(&at.remote, at.path.as_str());
                    Ok(())
                })
            });
            match removed {
                Ok(()) => {
                    window.push_notification(Notification::info(format!("The bookmark “{}” was removed.", b.name)), cx)
                }
                Err(e) => report_problem(format!("The bookmark could not be removed: {e}"), cx),
            }
            return;
        }
        let suggested = state.read(cx).bookmarks.unique_name(&super::tab_title(&at));
        dialogs::open_text_prompt(
            TextPrompt::new("Bookmark this folder", "Add bookmark")
                .description(display_path(&at))
                .placeholder("Name of the bookmark")
                .initial(suggested),
            window,
            cx,
            move |name, _, cx| {
                Shared::get(cx)
                    .update(cx, |s, cx| s.edit_bookmarks(cx, |list| list.add(&name, &at.remote, at.path.as_str())))
            },
            |_, _| {},
        );
    }

    /// The folder with this name in the list, whatever its case (UI-4).
    pub fn folder_named(&self, name: &str, cx: &App) -> Option<Location> {
        let d = self.table.read(cx).delegate();
        let lower = name.to_lowercase();
        let row = d.listing.all_rows().iter().find(|r| r.is_dir() && r.name.to_lowercase() == lower)?;
        self.location.join(&row.name).ok()
    }

    /// What this pane shows, for the comparison in the other pane (UI-4).
    pub fn other_side(&self, cx: &App) -> super::tools::OtherSide {
        super::tools::other_side(self.table.read(cx).delegate().listing.all_rows().iter())
    }

    pub fn set_compare(&mut self, other: Option<super::tools::OtherSide>, cx: &mut Context<Self>) {
        self.table.update(cx, |t, cx| {
            t.delegate_mut().compare = other;
            cx.notify();
        });
    }

    /// The difference written in a row, by name (for tests and the status of the comparison).
    pub fn mark_of(&self, name: &str, cx: &App) -> Option<super::tools::Mark> {
        let d = self.table.read(cx).delegate();
        let row = d.listing.all_rows().iter().find(|r| r.name.as_ref() == name)?;
        super::tools::compare_mark(row, d.compare.as_ref()?)
    }

    /// Show `folder` and select `name` in it once it has been read.
    pub fn show_and_select(&mut self, folder: Location, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.navigate(folder, window, cx);
        self.select_when_listed = Some(name.to_string().into());
    }

    /// Take the name filter away. Says whether there was one.
    fn clear_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.filter_input.read(cx).value().is_empty() {
            return false;
        }
        // Setting the text from here sends no change event, so the list is told as well.
        self.filter_input.update(cx, |input, cx| input.set_value("", window, cx));
        self.table.update(cx, |t, cx| {
            let d = t.delegate_mut();
            d.listing.set_filter("");
            d.selection.prune(&d.listing);
            sync_cursor(t, cx);
            cx.notify();
        });
        cx.emit(PaneEvent::Listed);
        cx.notify();
        true
    }

    pub fn filter_text(&self, cx: &App) -> String {
        self.filter_input.read(cx).value().to_string()
    }

    /// Go to the folder above without telling the other pane. `false` at the top.
    pub fn go_up_quietly(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(parent) = self.location.parent() else { return false };
        {
            let came_from = self.location.name().to_string();
            self.navigate(parent, window, cx);
            // Put the keyboard back on the folder we left once it is listed again.
            self.table.update(cx, |t, _| t.delegate_mut().cursor = Some(came_from.into()));
        }
        true
    }

    fn open_row(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(row) = self.table.read(cx).delegate().listing.row(ix).cloned() else { return };
        let Ok(target) = self.location.join(&row.name) else { return };
        if row.is_dir() {
            self.navigate(target, window, cx);
            cx.emit(PaneEvent::Entered(row.name.clone()));
        } else if target.is_local() {
            open_local(&target, cx);
        } else {
            window.push_notification(
                Notification::info(format!(
                    "“{}” is on {}. Choose View / Edit (F4) to open it here and upload what you change, or copy it to this computer.",
                    row.name, self.location.remote
                )),
                cx,
            );
        }
    }

    /// VFS-2: open the selected file in its program. A file of a remote is fetched
    /// first and watched, so that what is saved can be uploaded again.
    pub fn view_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let rows = self.selected_rows(cx);
        let [row] = rows.as_slice() else {
            window.push_notification(Notification::info("Select one file to view or edit."), cx);
            return;
        };
        if row.is_dir() {
            window.push_notification(
                Notification::info(format!("“{}” is a folder. Select a file to view or edit.", row.name)),
                cx,
            );
            return;
        }
        let Ok(target) = self.location.join(&row.name) else { return };
        if target.is_local() {
            open_local(&target, cx);
        } else {
            super::edit::open(target, row.size, window, cx);
        }
    }

    fn on_table_event(
        &mut self,
        table: &Entity<TableState<FileTable>>,
        event: &TableEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            TableEvent::SelectRow(ix) => table.update(cx, |t, cx| {
                let d = t.delegate_mut();
                if d.ignore_selects > 0 {
                    d.ignore_selects -= 1;
                } else {
                    d.select_only(*ix);
                }
                cx.notify();
            }),
            TableEvent::ClearSelection => table.update(cx, |t, cx| {
                let d = t.delegate_mut();
                if d.ignore_clears > 0 {
                    d.ignore_clears -= 1;
                } else {
                    d.selection.clear();
                    d.cursor = None;
                }
                cx.notify();
            }),
            TableEvent::DoubleClickedRow(ix) => self.open_row(*ix, window, cx),
            // UI-2: the menu is about the selection. A right click on a row outside the
            // selection selects that row; on empty space it selects nothing.
            // (`None` is also sent after every ordinary selection, so it says nothing.)
            TableEvent::RightClickedRow(Some(ix)) => table.update(cx, |t, cx| {
                let d = t.delegate_mut();
                let inside = d.listing.row(*ix).is_some_and(|r| d.selection.contains(&r.name));
                if !inside {
                    d.select_only(*ix);
                    sync_cursor(t, cx);
                }
                cx.notify();
            }),
            _ => {}
        }
    }

    /// UI-2: typing letters moves to the next name that starts with them.
    fn on_key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let m = event.keystroke.modifiers;
        if m.control || m.alt || m.platform || m.function {
            return;
        }
        let Some(text) = event.keystroke.key_char.as_deref() else { return };
        if text.is_empty() || text.chars().any(char::is_control) {
            return;
        }
        if self.typed_at.elapsed() > TYPE_AHEAD_PAUSE {
            self.typed.clear();
        }
        if text == " " && self.typed.is_empty() {
            return;
        }
        self.typed.push_str(text);
        self.typed_at = Instant::now();
        let typed = self.typed.clone();
        self.table.update(cx, |t, cx| {
            let d = t.delegate();
            let at = d.cursor.as_ref().and_then(|c| d.listing.index_of(c));
            let mut letters = typed.chars();
            let first = letters.next();
            // The same letter again steps through the names that start with it.
            let repeated = typed.chars().count() > 1 && letters.all(|c| Some(c) == first);
            let found = if repeated || typed.chars().count() == 1 {
                let prefix: String = first.into_iter().collect();
                d.listing.type_ahead(&prefix, at.map(|i| i + 1).unwrap_or(0))
            } else {
                d.listing.type_ahead(&typed, at.unwrap_or(0))
            };
            if let Some(ix) = found {
                t.delegate_mut().select_only(ix);
                sync_cursor(t, cx);
                t.scroll_to_row(ix, cx);
                cx.notify();
            }
        });
        cx.stop_propagation();
    }

    // ----- search, batch rename, preview (UI-5) ------------------------------

    pub fn search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        super::extras::open_search(cx.entity().downgrade(), self.location.clone(), window, cx);
    }

    pub fn batch_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let selected: Vec<String> = self.selected_rows(cx).iter().map(|r| r.name.to_string()).collect();
        if selected.is_empty() {
            window.push_notification(Notification::info("Select the items to rename first."), cx);
            return;
        }
        let others: Vec<String> = {
            let d = self.table.read(cx).delegate();
            d.listing.all_rows().iter().map(|r| r.name.to_string()).filter(|n| !selected.contains(n)).collect()
        };
        super::extras::open_batch_rename(self.location.clone(), selected, others, window, cx);
    }

    pub fn preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let rows = self.selected_rows(cx);
        let [row] = rows.as_slice() else {
            window.push_notification(Notification::info("Select one file to preview."), cx);
            return;
        };
        let Ok(target) = self.location.join(&row.name) else { return };
        super::extras::open_preview(target, row.size, row.is_dir(), window, cx);
    }

    // ----- keyboard and clipboard -------------------------------------------

    /// Put the keyboard in the list, on a row when there is one (UI-17).
    pub fn focus_list(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.table.update(cx, |t, cx| {
            if t.delegate().cursor.is_none() && t.delegate().listing.row(0).is_some() {
                t.delegate_mut().select_only(0);
                sync_cursor(t, cx);
                cx.notify();
            }
        });
        if self.table_is_drawn(cx) {
            self.table.focus_handle(cx).focus(window, cx);
        } else {
            // The table takes over as soon as it is drawn (see `render`).
            self.list_focus.focus(window, cx);
        }
    }

    pub fn list_has_focus(&self, window: &Window, cx: &App) -> bool {
        self.list_focus.is_focused(window) || self.table.focus_handle(cx).contains_focused(window, cx)
    }

    /// The table is drawn unless the folder failed to list, or is being read with nothing to show yet.
    fn table_is_drawn(&self, cx: &App) -> bool {
        match &self.load {
            Load::Failed(_) => false,
            Load::Connecting | Load::Reading => {
                self.table.read(cx).delegate().listing.total() > 0 || self.incoming.is_some()
            }
            Load::Ready => true,
        }
    }

    /// Ctrl+C / Ctrl+X: remember the selection for Ctrl+V in a file list; the
    /// system clipboard gets the paths as text.
    pub fn copy_files(&mut self, cut: bool, window: &mut Window, cx: &mut Context<Self>) {
        let sources = self.selected_locations(cx);
        if sources.is_empty() {
            let verb = if cut { "cut" } else { "copy" };
            window.push_notification(Notification::info(format!("Select what to {verb} first.")), cx);
            return;
        }
        let text = sources.iter().map(display_path).collect::<Vec<_>>().join("\n");
        cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
        let what = items(sources.len());
        cx.set_global(FileClipboard { sources, cut, text });
        let next = if cut { "Ctrl+V in a file list moves it there." } else { "Ctrl+V in a file list copies it there." };
        window.push_notification(Notification::info(format!("{what} ready to paste. {next}")), cx);
    }

    /// Ctrl+V: copy (or move, after Ctrl+X) into the folder shown. Files copied in
    /// the system's file manager are accepted too where the toolkit can read them.
    pub fn paste_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let item = cx.read_from_clipboard();
        let text = item.as_ref().and_then(ClipboardItem::text);
        let paths: Vec<std::path::PathBuf> = item
            .iter()
            .flat_map(|i| i.entries())
            .filter_map(|e| match e {
                ClipboardEntry::ExternalPaths(p) => Some(p.paths().to_vec()),
                _ => None,
            })
            .flatten()
            .collect();
        match what_to_paste(cx.try_global::<FileClipboard>(), text.as_deref(), &paths) {
            Paste::Own { sources, cut } => {
                if transfer_into(sources, self.location.clone(), cut, cx) && cut {
                    // What was cut is moved once.
                    cx.set_global(FileClipboard::default());
                }
            }
            Paste::FromSystem(paths) => {
                transfer_into(local_locations(&paths), self.location.clone(), false, cx);
            }
            Paste::Nothing => window.push_notification(
                Notification::info("There are no files to paste. Select files in a list and press Ctrl+C first."),
                cx,
            ),
        }
    }

    /// The paths of the selection (or of the folder shown) as text on the clipboard.
    pub fn copy_path(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut paths: Vec<String> = self.selected_locations(cx).iter().map(display_path).collect();
        if paths.is_empty() {
            paths.push(display_path(&self.location));
        }
        cx.write_to_clipboard(ClipboardItem::new_string(paths.join("\n")));
        let what = if paths.len() == 1 {
            "The path was copied.".to_string()
        } else {
            format!("{} paths were copied.", paths.len())
        };
        window.push_notification(Notification::info(what), cx);
    }

    /// UI-2: show the selected item (or the folder shown) in the system's file manager.
    pub fn reveal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let selected = self.selected_locations(cx);
        let target = match selected.as_slice() {
            [] => self.location.clone(),
            [one] => one.clone(),
            _ => {
                window.push_notification(Notification::info("Select one file or folder to show."), cx);
                return;
            }
        };
        let Some(path) = path_on_this_computer(&target, cx) else {
            let text = if target.is_local() {
                "Open a drive first.".to_string()
            } else {
                format!("{} is not on this computer, so its files cannot be shown there.", target.remote)
            };
            window.push_notification(Notification::info(text), cx);
            return;
        };
        if !path.exists() {
            report_problem(format!("“{}” is no longer there.", path.display()), cx);
        } else if path.parent().is_some() {
            cx.reveal_path(&path);
        } else {
            // The top has no folder above it to be shown in.
            cx.open_with_system(&path);
        }
    }

    /// UI-2: what the storage says about the selected item.
    pub fn properties(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let rows = self.selected_rows(cx);
        let [row] = rows.as_slice() else {
            window.push_notification(Notification::info("Select one file or folder to see its properties."), cx);
            return;
        };
        let Ok(target) = self.location.join(&row.name) else { return };
        let row = row.clone();
        let core = Core::get(cx).clone();
        let engine = core.engine.clone();
        let asked = target.clone();
        let stat = core.spawn(async move {
            let backend = engine.backend(&asked.remote).await?;
            backend.stat(&asked.path).await
        });
        cx.spawn_in(window, async move |_, cx| {
            let entry = match stat.await {
                Ok(Ok(entry)) => Ok(entry),
                Ok(Err(e)) => Err(e.message),
                Err(e) => Err(e.to_string()),
            };
            let _ = cx.update(|window, cx| {
                let (note, facts) = model::properties(&target, &row, entry);
                crate::logpage::open_facts(format!("Properties of “{}”", row.name), note, facts, None, window, cx);
            });
        })
        .detach();
    }

    /// UI-6: a link to the selected file that works for a limited time, where the storage can make one.
    pub fn share_link(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.table.read(cx).delegate().share_links {
            let place =
                if self.location.is_local() { "This computer".to_string() } else { self.location.remote.clone() };
            window.push_notification(Notification::info(format!("{place} cannot make share links.")), cx);
            return;
        }
        let rows = self.selected_rows(cx);
        let [row] = rows.as_slice() else {
            window.push_notification(Notification::info("Select one file to share."), cx);
            return;
        };
        let Ok(target) = self.location.join(&row.name) else { return };
        let name = row.name.clone();
        dialogs::open_text_prompt(
            TextPrompt::new(format!("Share “{name}”"), "Make the link")
                .description(model::share_question(self.share_gives_key))
                .initial("24".to_string()),
            window,
            cx,
            move |hours, window, cx| {
                let hours = model::share_hours(&hours)?;
                let core = Core::get(cx).clone();
                let engine = core.engine.clone();
                let asked = target.clone();
                let made = core.spawn(async move {
                    let backend = engine.backend(&asked.remote).await?;
                    backend.share_link(&asked.path, hours * 3600).await
                });
                let name = name.clone();
                let target = target.clone();
                window
                    .spawn(cx, async move |cx| {
                        let made = match made.await {
                            Ok(Ok(link)) => Ok(link),
                            Ok(Err(e)) => Err(e.message),
                            Err(e) => Err(e.to_string()),
                        };
                        let _ = cx.update(|window, cx| match made {
                            Ok(link) => super::extras::add_shared_link(
                                super::extras::SharedLink {
                                    name: name.to_string(),
                                    at: display_path(&target),
                                    link: link.url,
                                    expires_ms: link.expires_ms,
                                },
                                window,
                                cx,
                            ),
                            Err(e) => {
                                crate::log::error("files", None, &format!("share link for {target} failed: {e}"));
                                report_problem(
                                    format!("No link was made for “{name}”: {e}. Nothing was shared. Check the connection on the Remotes page and try again."),
                                    cx,
                                )
                            }
                        });
                    })
                    .detach();
                Ok(())
            },
            |_, _| {},
        );
    }

    fn toggle_hidden(&mut self, show: bool, cx: &mut Context<Self>) {
        self.set_show_hidden(show, cx);
        // Both panes and the next start follow the same choice.
        let saved = Shared::get(cx).update(cx, |s, cx| s.update_settings(cx, |s| s.ui.show_hidden = show));
        if let Err(e) = saved {
            report_problem(format!("The setting could not be saved: {e}"), cx);
        }
    }

    /// Files dragged in from the system's file manager are copied into the folder shown (UI-2).
    fn drop_external(&mut self, paths: &ExternalPaths, cx: &mut Context<Self>) {
        let sources = local_locations(paths.paths());
        if sources.is_empty() {
            report_problem(
                "What was dropped is not a file or folder of this computer, so nothing was copied.".to_string(),
                cx,
            );
            return;
        }
        transfer_into(sources, self.location.clone(), false, cx);
    }

    // ----- actions ---------------------------------------------------------

    fn selected_rows(&self, cx: &App) -> Vec<Row> {
        self.table.read(cx).delegate().selected_rows()
    }

    pub fn new_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.location.is_local() && self.location.path.is_root() && cfg!(windows) {
            window.push_notification(Notification::info("Open a drive first, then create the folder inside it."), cx);
            return;
        }
        let pane = cx.entity().downgrade();
        let location = self.location.clone();
        let existing: Vec<SharedString> =
            self.table.read(cx).delegate().listing.iter().map(|r| r.name.clone()).collect();
        dialogs::open_text_prompt(
            TextPrompt::new("New folder", "Create").placeholder("Folder name"),
            window,
            cx,
            move |name, _, cx| {
                let name = model::check_name_at(&name, model::windows_names(&location))?;
                if existing.iter().any(|n| n.as_ref() == name) {
                    return Err(format!("“{name}” already exists here."));
                }
                let target = location.join(&name).map_err(|e| e.message)?;
                let core = Core::get(cx).clone();
                let engine = core.engine.clone();
                let made = core.spawn(async move {
                    let backend = engine.backend(&target.remote).await?;
                    backend.mkdir(&target.path).await
                });
                let pane = pane.clone();
                cx.spawn(async move |cx| match made.await {
                    Ok(Ok(())) => {
                        let _ = pane.update(cx, |pane, cx| {
                            pane.refresh(cx);
                            pane.table.update(cx, |t, _| t.delegate_mut().cursor = Some(name.clone().into()));
                        });
                    }
                    Ok(Err(e)) => {
                        cx.update(|cx| report_problem(format!("The folder could not be created: {}", e.message), cx))
                    }
                    Err(_) => {}
                })
                .detach();
                Ok(())
            },
            |_, _| {},
        );
    }

    pub fn rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let rows = self.selected_rows(cx);
        let [row] = rows.as_slice() else {
            window.push_notification(Notification::info("Select one file or folder to rename."), cx);
            return;
        };
        let old = row.name.clone();
        let location = self.location.clone();
        let windows = model::windows_names(&location);
        let existing: Vec<SharedString> =
            self.table.read(cx).delegate().listing.iter().map(|r| r.name.clone()).collect();
        dialogs::open_text_prompt(
            TextPrompt::new(format!("Rename “{old}”"), "Rename").initial(old.to_string()),
            window,
            cx,
            move |name, _, cx| {
                let name = model::check_name_at(&name, windows)?;
                if name == old.as_ref() {
                    return Ok(());
                }
                if existing.iter().any(|n| n.as_ref() == name) {
                    return Err(format!("“{name}” already exists here. Choose another name."));
                }
                let from = location.join(&old).map_err(|e| e.message)?;
                let to = location.join(&name).map_err(|e| e.message)?;
                submit_job(JobSpec::mv(vec![from], Dest::Exact(to)), cx);
                Ok(())
            },
            |_, _| {},
        );
    }

    /// VFS-4: recycle bin where there is one, otherwise say that it is permanent.
    pub fn delete(&mut self, permanently: bool, window: &mut Window, cx: &mut Context<Self>) {
        let rows = self.selected_rows(cx);
        if rows.is_empty() {
            window.push_notification(Notification::info("Select what to delete first."), cx);
            return;
        }
        if self.location.is_local() && self.location.path.is_root() && cfg!(windows) {
            window.push_notification(Notification::info("A drive cannot be deleted."), cx);
            return;
        }
        let to_trash = self.trash && !permanently;
        let names: Vec<SharedString> = rows.iter().map(|r| r.name.clone()).collect();
        let place = if self.location.is_local() { "this computer".to_string() } else { self.location.remote.clone() };
        let prompt = delete_prompt(&names, rows.iter().any(Row::is_dir), to_trash, &place);
        let sources = self.selected_locations(cx);
        dialogs::confirm(prompt.title, prompt.description, prompt.ok_label, !to_trash, window, cx, move |_, cx| {
            let mut spec = JobSpec::delete(sources.clone());
            spec.options.permanent_delete = !to_trash;
            // The question was just asked and answered here.
            spec.options.assume_yes = true;
            submit_job(spec, cx);
        });
    }

    pub fn transfer(&mut self, move_: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_rows(cx).is_empty() {
            let verb = if move_ { "move" } else { "copy" };
            window.push_notification(Notification::info(format!("Select what to {verb} first.")), cx);
            return;
        }
        cx.emit(PaneEvent::Transfer { move_ });
    }

    fn set_show_hidden(&mut self, show: bool, cx: &mut Context<Self>) {
        self.table.update(cx, |t, cx| {
            let d = t.delegate_mut();
            d.listing.set_show_hidden(show);
            d.selection.prune(&d.listing);
            sync_cursor(t, cx);
            cx.notify();
        });
        cx.notify();
    }

    /// The setting changed (here, in the other pane, or in another process).
    pub fn apply_show_hidden(&mut self, show: bool, cx: &mut Context<Self>) {
        if self.table.read(cx).delegate().listing.show_hidden != show {
            self.set_show_hidden(show, cx);
        }
    }

    fn id(&self, what: &str) -> SharedString {
        format!("{}-{what}", self.side.id()).into()
    }

    fn places_button(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let pane = cx.entity().downgrade();
        let label = model::place_label(&self.location);
        Button::new(self.id("places"))
            .small()
            .icon(if self.location.is_local() { IconName::HardDrive } else { IconName::Globe })
            .label(label)
            .tooltip("Choose this computer, a saved remote or a bookmark (Alt+Down, then Enter)")
            .track_focus(&self.places_focus)
            .dropdown_menu(move |menu, _, cx| {
                let go = |location: Location| {
                    let pane = pane.clone();
                    move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                        let _ = pane.update(cx, |pane, cx| pane.navigate(location.clone(), window, cx));
                    }
                };
                let mut menu = menu.item(PopupMenuItem::new("Home folder").on_click(go(model::home_location()))).item(
                    PopupMenuItem::new(if cfg!(windows) { "This computer (all drives)" } else { "This computer (/)" })
                        .on_click(go(Location::local(VPath::root()))),
                );
                let state = Shared::get(cx);
                let state = state.read(cx);
                let remotes: Vec<String> = state.remotes.list.iter().map(|r| r.name.clone()).collect();
                let bookmarks = &state.bookmarks.list;
                // A menu of many places scrolls instead of leaving the window.
                if remotes.len() + bookmarks.len() > 12 {
                    menu = menu.scrollable(true).max_h(gpui_kit::px(420.));
                }
                if remotes.is_empty() {
                    menu = menu.separator().label("No remotes saved yet. Add one on the Remotes page.");
                } else {
                    menu = menu.separator();
                    for name in remotes {
                        let pane = pane.clone();
                        menu = menu.item(PopupMenuItem::new(name.clone()).on_click(move |_, window, cx| {
                            let _ = pane.update(cx, |pane, cx| pane.open_remote(&name, window, cx));
                        }));
                    }
                }
                if !bookmarks.is_empty() {
                    menu = menu.separator().label("Bookmarks");
                    for b in bookmarks {
                        let Some(target) = places::bookmark_target(b) else { continue };
                        let max = if matches!(target, places::Target::Folder(_)) { 48 } else { 32 };
                        let item = PopupMenuItem::new(format!("{}  ({})", b.name, places::bookmark_place(b, max)));
                        menu = menu.item(match target {
                            places::Target::Folder(location) => item.on_click(go(location)),
                            places::Target::Pair { .. } => {
                                let (pane, b) = (pane.clone(), b.clone());
                                item.on_click(move |_, _, cx| {
                                    let _ = pane.update(cx, |_, cx| cx.emit(PaneEvent::OpenPair(b.clone())));
                                })
                            }
                        });
                    }
                }
                menu
            })
    }
}

/// Open a file of this computer in the program the system uses for it.
/// Where `at` is on this computer, a folder of this computer saved as a remote included.
pub fn path_on_this_computer(at: &Location, cx: &App) -> Option<std::path::PathBuf> {
    let backend = if at.is_local() {
        ls_backends::LocalBackend::whole_machine()
    } else {
        match &Shared::get(cx).read(cx).remotes.get(&at.remote)?.kind {
            ls_config::RemoteKind::Local { path } => ls_backends::LocalBackend::rooted(ls_remotes::expand_home(path)),
            _ => return None,
        }
    };
    backend.os_path(&at.path).ok().map(crate::queue::plain_os_path)
}

fn open_local(target: &Location, cx: &mut App) {
    match ls_backends::LocalBackend::whole_machine().os_path(&target.path) {
        Ok(path) => cx.open_with_system(&path),
        Err(e) => report_problem(e.message, cx),
    }
}

impl Render for FilePane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if std::mem::take(&mut self.path_is_old) {
            let shown = display_path(&self.location);
            self.path_input.update(cx, |input, cx| input.set_value(shown, window, cx));
        }
        // UI-17: the keyboard stays in the list while the table comes and goes.
        let table_focus = self.table.focus_handle(cx);
        if self.table_is_drawn(cx) {
            if self.list_focus.is_focused(window) {
                table_focus.focus(window, cx);
            }
        } else if table_focus.is_focused(window) {
            self.list_focus.focus(window, cx);
        }
        let table = self.table.read(cx);
        let d = table.delegate();
        let status = status_line(&d.listing, &d.selection);
        let nothing_selected = d.selection.is_empty();
        let one_selected = d.selection.len() == 1;
        let no_rows = d.listing.total() == 0;
        let show_hidden = d.listing.show_hidden;
        let selected_count = d.selection.len();
        let share_links = d.share_links;
        let on_this_computer = path_on_this_computer(&self.location, cx).is_some();
        let at_top = self.location.parent().is_none();
        let bookmarked = self.is_bookmarked(cx);
        let (copy_label, move_label) = match self.side {
            Side::Left => ("Copy →", "Move →"),
            Side::Right => ("← Copy", "← Move"),
        };
        let where_ = if self.location.is_local() { "this computer".to_string() } else { self.location.remote.clone() };
        let places = self.places_button(cx);
        let theme = cx.theme();

        let body = match &self.load {
            Load::Failed(error) => crate::ui::region(self.id("error"))
                .v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_3()
                .p_6()
                .child(
                    h_flex()
                        .gap_2()
                        .text_sm()
                        .text_color(theme.danger)
                        .child(gpui_kit::component::Icon::new(IconName::TriangleAlert).small())
                        .child(crate::ui::text(self.id("error-text"), model::listing_problem(&where_, error))),
                )
                .child(
                    Button::new(self.id("retry"))
                        .small()
                        .label("Try again")
                        .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                )
                .into_any_element(),
            Load::Connecting | Load::Reading if no_rows && self.incoming.is_none() => {
                crate::ui::region(self.id("loading"))
                    .v_flex()
                    .size_full()
                    .items_center()
                    .justify_center()
                    .gap_3()
                    .child(Spinner::new())
                    .child(div().text_sm().text_color(theme.muted_foreground).child(if self.load == Load::Connecting {
                        format!("Connecting to {where_}…")
                    } else {
                        "Reading the folder…".to_string()
                    }))
                    .child(
                        Button::new(self.id("cancel"))
                            .small()
                            .label("Stop")
                            .on_click(cx.listener(|this, _, _, cx| this.cancel_load(cx))),
                    )
                    .into_any_element()
            }
            _ => DataTable::new(&self.table)
                .stripe(false)
                .bordered(false)
                .accessibility_label(format!(
                    "Files on the {} side, in {}",
                    self.side.id(),
                    display_path(&self.location)
                ))
                .into_any_element(),
        };

        v_flex()
            .id(self.id("pane"))
            .size_full()
            .min_w_0()
            .min_h_0()
            .child(
                h_flex()
                    .gap_1()
                    .p_2()
                    .child(places)
                    .child(
                        Button::new(self.id("up"))
                            .small()
                            .icon(IconName::ArrowUp)
                            .tooltip("Go to the folder above (Backspace)")
                            .disabled(at_top)
                            .on_click(cx.listener(|this, _, window, cx| this.go_up(window, cx))),
                    )
                    .child(
                        Button::new(self.id("refresh"))
                            .small()
                            .icon(IconName::RefreshCw)
                            .tooltip("Read this folder again (Ctrl+R)")
                            .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                    )
                    .child(
                        div().flex_1().min_w_0().child(
                            Input::new(&self.path_input)
                                .id(self.id("path"))
                                .aria_label(format!("Path of the {} side", self.side.id()))
                                .small(),
                        ),
                    )
                    .child(
                        Button::new(self.id("bookmark"))
                            .small()
                            .icon(if bookmarked { LucideIcon::BookmarkCheck } else { LucideIcon::Bookmark })
                            .tooltip(if bookmarked {
                                "Take the bookmark of this folder away (Ctrl+D)"
                            } else {
                                "Bookmark this folder (Ctrl+D)"
                            })
                            .disabled(self.to_start)
                            .on_click(cx.listener(|this, _, window, cx| this.toggle_bookmark(window, cx))),
                    ),
            )
            .when_some_text(self.path_error.clone(), theme.danger)
            .child(
                h_flex()
                    .gap_1()
                    .px_2()
                    .pb_2()
                    .flex_wrap()
                    .child(
                        Button::new(self.id("new-folder"))
                            .small()
                            .label("New folder")
                            .on_click(cx.listener(|this, _, window, cx| this.new_folder(window, cx))),
                    )
                    .child(
                        Button::new(self.id("rename"))
                            .small()
                            .label("Rename")
                            .tooltip("Rename the selected item (F2)")
                            .disabled(!one_selected)
                            .on_click(cx.listener(|this, _, window, cx| this.rename(window, cx))),
                    )
                    .child(
                        Button::new(self.id("delete"))
                            .small()
                            .label("Delete")
                            .tooltip("Delete the selection (Del). Shift+Del skips the recycle bin.")
                            .disabled(nothing_selected)
                            .on_click(cx.listener(|this, _, window, cx| this.delete(false, window, cx))),
                    )
                    .child(
                        Button::new(self.id("copy"))
                            .small()
                            .primary()
                            .label(copy_label)
                            .tooltip("Copy the selection to the other side (F5)")
                            .disabled(nothing_selected)
                            .on_click(cx.listener(|this, _, window, cx| this.transfer(false, window, cx))),
                    )
                    .child(
                        Button::new(self.id("move"))
                            .small()
                            .label(move_label)
                            .tooltip("Move the selection to the other side (F6)")
                            .disabled(nothing_selected)
                            .on_click(cx.listener(|this, _, window, cx| this.transfer(true, window, cx))),
                    )
                    .child(
                        Button::new(self.id("batch-rename"))
                            .small()
                            .label("Rename by rule…")
                            .tooltip("Rename the selected items by a pattern, find and replace, or case (Shift+F2)")
                            .disabled(nothing_selected)
                            .on_click(cx.listener(|this, _, window, cx| this.batch_rename(window, cx))),
                    )
                    .child(
                        Button::new(self.id("search"))
                            .small()
                            .label("Search…")
                            .tooltip("Search this folder and the folders inside it (Ctrl+Shift+F)")
                            .on_click(cx.listener(|this, _, window, cx| this.search(window, cx))),
                    )
                    .child(
                        Button::new(self.id("preview"))
                            .small()
                            .label("Preview")
                            .tooltip("Show the selected text file or picture (Space)")
                            .disabled(!one_selected)
                            .on_click(cx.listener(|this, _, window, cx| this.preview(window, cx))),
                    )
                    .child(
                        div()
                            .w(gpui_kit::px(190.))
                            // Escape in the filter box empties it and goes back to the list.
                            .capture_action(cx.listener(|this, _: &gpui_kit::component::input::Escape, window, cx| {
                                if this.clear_filter(window, cx) {
                                    cx.stop_propagation();
                                }
                                this.focus_list(window, cx);
                            }))
                            .child(
                                Input::new(&self.filter_input)
                                    .id(self.id("filter"))
                                    .aria_label(format!("Filter the names on the {} side", self.side.id()))
                                    .cleanable(true)
                                    .small(),
                            ),
                    )
                    .child(div().flex_1())
                    .child(
                        Checkbox::new(self.id("hidden"))
                            .label("Show hidden")
                            .checked(show_hidden)
                            .on_change(cx.listener(|this, show: &bool, _, cx| this.toggle_hidden(*show, cx))),
                    ),
            )
            .child(
                div()
                    .id(self.id("table"))
                    .flex_1()
                    .min_h_0()
                    .border_t_1()
                    .border_color(theme.border)
                    .track_focus(&self.list_focus)
                    .key_context(keys::FILE_PANE)
                    // Escape in the list takes the filter away first; with no filter it does what it did.
                    .capture_action(cx.listener(|this, _: &gpui_kit::base::actions::Cancel, window, cx| {
                        if this.clear_filter(window, cx) {
                            cx.stop_propagation();
                        }
                    }))
                    .on_action(cx.listener(|_, _: &SwitchPane, _, cx| cx.emit(PaneEvent::SwitchPane)))
                    .on_action(cx.listener(|_, _: &keys::NewTab, _, cx| cx.emit(PaneEvent::Tab(TabAction::New))))
                    .on_action(cx.listener(|_, _: &keys::CloseTab, _, cx| cx.emit(PaneEvent::Tab(TabAction::Close))))
                    .on_action(cx.listener(|_, _: &keys::NextTab, _, cx| cx.emit(PaneEvent::Tab(TabAction::Next))))
                    .on_action(
                        cx.listener(|_, _: &keys::PreviousTab, _, cx| cx.emit(PaneEvent::Tab(TabAction::Previous))),
                    )
                    .on_action(cx.listener(|_, _: &keys::BrowseTogether, _, cx| cx.emit(PaneEvent::BrowseTogether)))
                    .on_action(cx.listener(|_, _: &keys::CompareFolders, _, cx| cx.emit(PaneEvent::CompareFolders)))
                    .on_action(cx.listener(|this, _: &keys::FocusFilter, window, cx| {
                        this.filter_input.update(cx, |input, cx| input.focus(window, cx));
                    }))
                    .on_action(|_: &keys::ShareLinksList, window, cx| super::extras::open_links(None, window, cx))
                    .on_action(cx.listener(|this, _: &keys::SearchHere, window, cx| this.search(window, cx)))
                    .on_action(cx.listener(|this, _: &keys::BatchRename, window, cx| this.batch_rename(window, cx)))
                    .on_action(cx.listener(|this, _: &keys::QuickPreview, window, cx| this.preview(window, cx)))
                    .on_action(cx.listener(|this, _: &keys::ViewEdit, window, cx| this.view_edit(window, cx)))
                    .on_action(cx.listener(|this, _: &CopyFiles, window, cx| this.copy_files(false, window, cx)))
                    .on_action(cx.listener(|this, _: &CutFiles, window, cx| this.copy_files(true, window, cx)))
                    .on_action(cx.listener(|this, _: &PasteFiles, window, cx| this.paste_files(window, cx)))
                    .on_action(cx.listener(|this, _: &CopyPath, window, cx| this.copy_path(window, cx)))
                    .on_action(cx.listener(|this, _: &keys::Reveal, window, cx| this.reveal(window, cx)))
                    .on_action(cx.listener(|this, _: &Properties, window, cx| this.properties(window, cx)))
                    .on_action(cx.listener(|this, _: &ShareLink, window, cx| this.share_link(window, cx)))
                    .on_action(cx.listener(|this, _: &FocusPath, window, cx| {
                        this.path_input.update(cx, |input, cx| input.focus(window, cx));
                    }))
                    .on_action(cx.listener(|this, _: &BookmarkFolder, window, cx| this.toggle_bookmark(window, cx)))
                    .on_action(cx.listener(|this, _: &ChoosePlace, window, cx| this.places_focus.focus(window, cx)))
                    .on_action(cx.listener(|this, _: &ToggleHidden, _, cx| {
                        let show = !this.table.read(cx).delegate().listing.show_hidden;
                        this.toggle_hidden(show, cx);
                    }))
                    // A right click below the rows is about the folder: nothing stays selected.
                    .on_mouse_down(
                        gpui_kit::MouseButton::Right,
                        cx.listener(|this, _, _, cx| {
                            this.table.update(cx, |t, cx| {
                                if t.right_clicked_row().is_none() {
                                    let d = t.delegate_mut();
                                    d.selection.clear();
                                    d.cursor = None;
                                    sync_cursor(t, cx);
                                    cx.notify();
                                }
                            });
                        }),
                    )
                    .drag_over::<ExternalPaths>(|style, _, _, cx| style.bg(cx.theme().drop_target))
                    .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| this.drop_external(paths, cx)))
                    .on_key_down(cx.listener(Self::on_key_down))
                    .on_action(cx.listener(|this, _: &Rename, window, cx| this.rename(window, cx)))
                    .on_action(cx.listener(|this, _: &Delete, window, cx| this.delete(false, window, cx)))
                    .on_action(cx.listener(|this, _: &DeletePermanently, window, cx| this.delete(true, window, cx)))
                    .on_action(cx.listener(|this, _: &CopyAcross, window, cx| this.transfer(false, window, cx)))
                    .on_action(cx.listener(|this, _: &MoveAcross, window, cx| this.transfer(true, window, cx)))
                    .on_action(cx.listener(|this, _: &GoUp, window, cx| this.go_up(window, cx)))
                    .on_action(cx.listener(|this, _: &Refresh, _, cx| this.refresh(cx)))
                    .on_action(cx.listener(|this, _: &NewFolder, window, cx| this.new_folder(window, cx)))
                    .on_action(cx.listener(|this, _: &OpenSelected, window, cx| {
                        let d = this.table.read(cx).delegate();
                        if let Some(ix) = d.cursor.as_ref().and_then(|c| d.listing.index_of(c)) {
                            this.open_row(ix, window, cx);
                        }
                    }))
                    .on_action(cx.listener(|this, _: &SelectAll, _, cx| {
                        this.table.update(cx, |t, cx| {
                            let d = t.delegate_mut();
                            d.selection.select_all(&d.listing);
                            cx.notify();
                        });
                    }))
                    .drag_over::<DraggedFiles>(|style, _, _, cx| style.bg(cx.theme().drop_target))
                    .on_drop(cx.listener(|this, files: &DraggedFiles, window, cx| {
                        if files.from != this.side {
                            // Dropping copies; holding Shift moves.
                            cx.emit(PaneEvent::Dropped { files: files.clone(), move_: window.modifiers().shift });
                        }
                    }))
                    .context_menu(move |menu, _, _| file_menu(menu, selected_count, share_links, on_this_computer))
                    .child(body),
            )
            .child(
                h_flex()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .border_t_1()
                    .border_color(theme.border)
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(crate::ui::text(self.id("status"), status).flex_1().min_w_0().truncate())
                    .children(self.is_loading().then(|| {
                        h_flex().gap_1().child(Spinner::new().xsmall()).child(if self.load == Load::Connecting {
                            "Connecting…"
                        } else {
                            "Reading…"
                        })
                    })),
            )
    }
}

trait WhenSomeText: Sized {
    fn when_some_text(self, text: Option<SharedString>, color: gpui_kit::Hsla) -> Self;
}

impl<E: ParentElement> WhenSomeText for E {
    fn when_some_text(self, text: Option<SharedString>, color: gpui_kit::Hsla) -> Self {
        match text {
            Some(text) => {
                self.child(crate::ui::outcome("path-problem", false, text).px_2().pb_1().text_xs().text_color(color))
            }
            None => self,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ls_vfs::EntryKind;

    #[test]
    fn status_counts_items_selection_and_hidden() {
        let mut l = Listing::default();
        l.extend([
            Row::new("clips", EntryKind::Dir, 0, None),
            Row::new("a.mov", EntryKind::File, 1024, None),
            Row::new("b.mov", EntryKind::File, 2048, None),
            Row::new(".cache", EntryKind::File, 5, None),
        ]);
        let mut s = Selection::default();
        assert_eq!(status_line(&l, &s), "3 items  ·  1 hidden");
        s.set_single(&l, 1);
        s.toggle(&l, 2);
        assert_eq!(status_line(&l, &s), "2 of 3 selected, 3.0 KiB  ·  1 hidden");
        let mut only_folder = Selection::default();
        only_folder.set_single(&l, 0);
        l.set_show_hidden(true);
        assert_eq!(status_line(&l, &only_folder), "1 of 4 selected");
    }
}
