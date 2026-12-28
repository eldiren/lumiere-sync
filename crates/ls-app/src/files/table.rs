//! The file list: a virtualized table over a [`Listing`], with a selection
//! that can hold many rows.

use super::model::{Listing, Row, Selection, SortKey};
use crate::format::{date, entry_kind, human};
use crate::keys;
use gpui_kit::component::menu::PopupMenu;
use gpui_kit::component::table::{Column, ColumnSort, TableDelegate, TableState};
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, StyledExt as _, h_flex};
use gpui_kit::{
    App, AppContext as _, ClickEvent, Context, Div, InteractiveElement as _, IntoElement, ParentElement as _, Render,
    SharedString, Stateful, StatefulInteractiveElement as _, Styled as _, Window, div, px,
};
use ls_engine::Location;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Left,
    Right,
}

impl Side {
    pub fn id(self) -> &'static str {
        match self {
            Side::Left => "left",
            Side::Right => "right",
        }
    }
    pub fn other(self) -> Side {
        match self {
            Side::Left => Side::Right,
            Side::Right => Side::Left,
        }
    }
}

/// What is carried while rows are dragged from one pane to the other.
#[derive(Debug, Clone, PartialEq)]
pub struct DraggedFiles {
    pub from: Side,
    pub sources: Vec<Location>,
}

struct DragPreview(SharedString);

impl Render for DragPreview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        div()
            .px_2()
            .py_1()
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.border)
            .bg(theme.popover)
            .text_color(theme.popover_foreground)
            .text_sm()
            .child(self.0.clone())
    }
}

pub struct FileTable {
    pub side: Side,
    /// The folder shown; the base for drag sources.
    pub location: Location,
    pub listing: Listing,
    pub selection: Selection,
    /// The row the keyboard is on, by name so it survives sorting.
    pub cursor: Option<SharedString>,
    /// `SelectRow` / `ClearSelection` events caused by our own bookkeeping, to be ignored.
    pub ignore_selects: u32,
    pub ignore_clears: u32,
    pub empty_text: SharedString,
    /// The storage shown can make share links (UI-6).
    pub share_links: bool,
    /// UI-4: what the other pane shows, when the differences are being marked.
    pub compare: Option<super::tools::OtherSide>,
}

/// What showing an item in the system's file manager is called on this system.
pub const REVEAL_LABEL: &str = if cfg!(target_os = "macos") {
    "Reveal in Finder"
} else if cfg!(windows) {
    "Reveal in File Explorer"
} else {
    "Reveal in file manager"
};

/// The menu of a file list (UI-2). Its entries are the same actions as the
/// keys, so the two always do the same thing. `selected`: how many rows are selected.
/// `on_this_computer`: the system's file manager can show them.
pub fn file_menu(menu: PopupMenu, selected: usize, share_links: bool, on_this_computer: bool) -> PopupMenu {
    let none = selected == 0;
    let not_one = selected != 1;
    let mut menu = menu
        .menu_with_disabled("Open", Box::new(keys::OpenSelected), not_one)
        .menu_with_disabled("View / Edit", Box::new(keys::ViewEdit), not_one)
        .separator()
        .menu_with_disabled("Copy to the other side", Box::new(keys::CopyAcross), none)
        .menu_with_disabled("Move to the other side", Box::new(keys::MoveAcross), none)
        .separator()
        .menu_with_disabled("Copy", Box::new(keys::CopyFiles), none)
        .menu_with_disabled("Cut", Box::new(keys::CutFiles), none)
        .menu("Paste into this folder", Box::new(keys::PasteFiles))
        .separator()
        .menu_with_disabled("Rename", Box::new(keys::Rename), not_one)
        .menu_with_disabled("Rename by a rule…", Box::new(keys::BatchRename), none)
        .menu_with_disabled("Preview", Box::new(keys::QuickPreview), not_one)
        .menu_with_disabled("Delete", Box::new(keys::Delete), none)
        .menu("New folder", Box::new(keys::NewFolder))
        .separator()
        .menu("Copy path", Box::new(keys::CopyPath));
    if on_this_computer {
        menu = menu.menu_with_disabled(REVEAL_LABEL, Box::new(keys::Reveal), selected > 1);
    }
    if share_links {
        menu = menu.menu_with_disabled("Share link…", Box::new(keys::ShareLink), not_one);
    }
    menu.menu_with_disabled("Properties", Box::new(keys::Properties), not_one)
        .separator()
        .menu("Search in this folder…", Box::new(keys::SearchHere))
        .menu("Open in a new tab", Box::new(keys::NewTab))
        .menu("Select all", Box::new(keys::SelectAll))
        .menu("Read the folder again", Box::new(keys::Refresh))
}

const COLUMNS: [(&str, &str, f32, SortKey); 4] = [
    ("name", "Name", 300., SortKey::Name),
    ("size", "Size", 90., SortKey::Size),
    ("modified", "Modified", 140., SortKey::Modified),
    ("kind", "Kind", 110., SortKey::Kind),
];

impl FileTable {
    pub fn new(side: Side, location: Location) -> Self {
        Self {
            side,
            location,
            listing: Listing::default(),
            selection: Selection::default(),
            cursor: None,
            ignore_selects: 0,
            ignore_clears: 0,
            empty_text: "This folder is empty.".into(),
            share_links: false,
            compare: None,
        }
    }

    /// Selected rows as locations, in the order shown.
    pub fn selected_locations(&self) -> Vec<Location> {
        self.selection.rows(&self.listing).filter_map(|r| self.location.join(&r.name).ok()).collect()
    }

    pub fn selected_rows(&self) -> Vec<Row> {
        self.selection.rows(&self.listing).cloned().collect()
    }

    /// Select exactly this row and put the keyboard on it.
    pub fn select_only(&mut self, ix: usize) {
        self.selection.set_single(&self.listing, ix);
        self.cursor = self.listing.row(ix).map(|r| r.name.clone());
    }

    fn drag_sources(&self, name: &SharedString) -> Vec<Location> {
        if self.selection.contains(name) {
            self.selected_locations()
        } else {
            self.location.join(name).into_iter().collect()
        }
    }
}

/// Point the table's own cursor at the row the delegate says the keyboard is on.
/// Call after rows were added, removed or reordered.
pub fn sync_cursor(table: &mut TableState<FileTable>, cx: &mut Context<TableState<FileTable>>) {
    let d = table.delegate();
    let want = d.cursor.as_ref().and_then(|name| d.listing.index_of(name));
    if table.selected_row() == want {
        return;
    }
    match want {
        Some(ix) => {
            table.delegate_mut().ignore_selects += 1;
            table.set_selected_row(ix, cx);
        }
        None => {
            table.delegate_mut().cursor = None;
            table.delegate_mut().ignore_clears += 1;
            table.clear_selection(cx);
        }
    }
}

impl TableDelegate for FileTable {
    fn columns_count(&self, _: &App) -> usize {
        COLUMNS.len()
    }

    fn rows_count(&self, _: &App) -> usize {
        self.listing.len()
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        let (key, name, width, _) = COLUMNS[col_ix];
        let column = Column::new(key, name).width(px(width)).sortable();
        if key == "size" { column.text_right() } else { column }
    }

    fn perform_sort(&mut self, col_ix: usize, sort: ColumnSort, _: &mut Window, cx: &mut Context<TableState<Self>>) {
        match sort {
            ColumnSort::Descending => self.listing.set_sort(COLUMNS[col_ix].3, true),
            ColumnSort::Ascending => self.listing.set_sort(COLUMNS[col_ix].3, false),
            ColumnSort::Default => self.listing.set_sort(SortKey::Name, false),
        }
        // Row numbers changed under the table: move its cursor once this call has returned.
        let table = cx.entity();
        cx.defer(move |cx| table.update(cx, sync_cursor));
        cx.notify();
    }

    fn render_tr(&mut self, row_ix: usize, _: &mut Window, cx: &mut Context<TableState<Self>>) -> Stateful<Div> {
        let Some(row) = self.listing.row(row_ix) else { return div().id(("row", row_ix)) };
        let name = row.name.clone();
        let selected = self.selection.contains(&name);
        let side = self.side;
        let payload = DraggedFiles { from: side, sources: self.drag_sources(&name) };
        let preview: SharedString = match payload.sources.len() {
            1 => name.clone(),
            n => crate::format::items(n).into(),
        };
        let theme = cx.theme();
        div()
            .id(SharedString::from(format!("{}-row-{name}", side.id())))
            .when_selected(selected, theme.table_active)
            .aria_selected(selected)
            .on_drag(payload, move |_, _, _, cx| cx.new(|_| DragPreview(preview.clone())))
            // UI-2: carried out of the window, files of this computer are handed to the
            // system as files. The toolkit does this on macOS only.
            .external_drag_payload(|files: &DraggedFiles, _, _| {
                let local = ls_backends::LocalBackend::whole_machine();
                let paths: Vec<(std::path::PathBuf, bool)> = files
                    .sources
                    .iter()
                    .filter(|s| s.is_local())
                    .filter_map(|s| local.os_path(&s.path).ok())
                    .map(|p| {
                        let is_dir = p.is_dir();
                        (p, is_dir)
                    })
                    .collect();
                (!paths.is_empty() && paths.len() == files.sources.len())
                    .then(|| gpui_kit::ExternalDragPayload::Files(gpui_kit::FileDragPaths::new(paths)))
            })
            .on_click(cx.listener(move |table, event: &ClickEvent, _, cx| {
                let modifiers = event.modifiers();
                let d = table.delegate_mut();
                if modifiers.secondary(cx) {
                    d.selection.toggle(&d.listing, row_ix);
                    if d.selection.contains(&name) {
                        d.cursor = Some(name.clone());
                    } else if d.cursor.as_ref() == Some(&name) {
                        d.cursor = d.selection.rows(&d.listing).next().map(|r| r.name.clone());
                    }
                    sync_cursor(table, cx);
                } else if modifiers.shift {
                    d.selection.extend_to(&d.listing, row_ix);
                    d.cursor = Some(name.clone());
                    sync_cursor(table, cx);
                } else {
                    // The table selects the row itself and reports it; the pane then
                    // makes it the only selected row.
                }
                cx.notify();
            }))
    }

    fn context_menu(
        &mut self,
        _: usize,
        menu: PopupMenu,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> PopupMenu {
        // The pane selects the row that was clicked, so the menu is about the selection.
        let on_this_computer = super::pane::path_on_this_computer(&self.location, cx).is_some();
        file_menu(menu, self.selection.len().max(1), self.share_links, on_this_computer)
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let Some(row) = self.listing.row(row_ix) else { return div().into_any_element() };
        let selected = self.selection.contains(&row.name);
        match COLUMNS[col_ix].0 {
            "name" => h_flex()
                .gap_2()
                .min_w_0()
                // UI-17: a selected row has a check mark, not only a tint.
                .child(if selected {
                    Icon::new(IconName::Check).small().text_color(cx.theme().foreground)
                } else {
                    Icon::new(if row.is_dir() { IconName::Folder } else { IconName::File })
                        .small()
                        .text_color(cx.theme().muted_foreground)
                })
                .child(div().min_w_0().truncate().child(row.name.clone()))
                // UI-4: the difference is written out; the colour is extra.
                .children(self.compare.as_ref().and_then(|other| super::tools::compare_mark(row, other)).map(|mark| {
                    div()
                        .flex_shrink_0()
                        .px_1()
                        .rounded(cx.theme().radius)
                        .border_1()
                        .border_color(cx.theme().border)
                        // In the colour of the text, so it reads on a selected row as well.
                        .text_xs()
                        .child(mark.label())
                }))
                .into_any_element(),
            "size" => div().child(if row.is_dir() { String::new() } else { human(row.size) }).into_any_element(),
            "modified" => div().child(date(row.mtime_ms)).into_any_element(),
            _ => div().truncate().child(entry_kind(row.kind, &row.name)).into_any_element(),
        }
    }

    fn cell_label(&self, row_ix: usize, col_ix: usize, _: &App) -> Option<SharedString> {
        let row = self.listing.row(row_ix)?;
        Some(match COLUMNS[col_ix].0 {
            "name" => row.name.clone(),
            "size" if row.is_dir() => "".into(),
            "size" => human(row.size).into(),
            "modified" => date(row.mtime_ms).into(),
            _ => entry_kind(row.kind, &row.name).into(),
        })
    }

    fn row_label(&self, row_ix: usize, _: &App) -> Option<SharedString> {
        self.listing.row(row_ix).map(|r| {
            let kind = if r.is_dir() { "folder" } else { "file" };
            let mark = self
                .compare
                .as_ref()
                .and_then(|other| super::tools::compare_mark(r, other))
                .map(|m| format!(", {}", m.label()))
                .unwrap_or_default();
            if self.selection.contains(&r.name) {
                format!("{}, {kind}{mark}, selected", r.name).into()
            } else {
                format!("{}, {kind}{mark}", r.name).into()
            }
        })
    }

    fn render_empty(&mut self, _: &mut Window, cx: &mut Context<TableState<Self>>) -> impl IntoElement {
        crate::ui::text(SharedString::from(format!("{}-empty", self.side.id())), self.empty_text.clone())
            .h_flex()
            .size_full()
            .justify_center()
            .text_sm()
            .text_color(cx.theme().muted_foreground)
    }
}

trait WhenSelected: Sized {
    fn when_selected(self, selected: bool, color: gpui_kit::Hsla) -> Self;
}

impl WhenSelected for Stateful<Div> {
    fn when_selected(self, selected: bool, color: gpui_kit::Hsla) -> Self {
        if selected { self.bg(color) } else { self }
    }
}
