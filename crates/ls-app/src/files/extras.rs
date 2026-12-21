//! The dialogs of the file tools: batch rename, recursive search, quick
//! preview and share links (UI-5, UI-6).

use super::pane::FilePane;
use super::tools::{
    CaseChange, NameFilter, PictureKind, PreviewPlan, RenameRow, RenameRule, as_text, plan_rename_at, preview_plan,
    rename_verdict,
};
use super::{report_problem, submit_job_in};
use crate::bridge::Core;
use crate::files::model::display_path;
use crate::keys::{self, DialogCancel};
use crate::ui;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::DialogId;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::radio::{Radio, RadioGroup};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Sizable as _, StyledExt as _, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, ClipboardItem, Context, Entity, Global, Image, ImageFormat, InteractiveElement as _,
    IntoElement, ObjectFit, ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _,
    StyledImage as _, Subscription, Task, WeakEntity, Window, div, img, px,
};
use ls_engine::{Action, JobSpec, Location};
use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

type DialogSlot = Rc<Cell<Option<DialogId>>>;

fn close(slot: &DialogSlot, window: &mut Window, cx: &mut App) {
    if let Some(id) = slot.get() {
        window.close_dialog_by_id(id, cx);
    }
}

// ---------------------------------------------------------------------------
// Batch rename
// ---------------------------------------------------------------------------

/// How many rows of the preview are drawn. All of them are checked.
const RENAME_ROWS_SHOWN: usize = 200;

const RENAME_MODES: [(&str, &str); 3] = [
    ("rename-mode-pattern", "Pattern with a counter"),
    ("rename-mode-replace", "Find and replace"),
    ("rename-mode-case", "Change case"),
];
const CASES: [(CaseChange, &str, &str); 3] = [
    (CaseChange::Lower, "rename-case-lower", "lower case"),
    (CaseChange::Upper, "rename-case-upper", "UPPER CASE"),
    (CaseChange::Title, "rename-case-title", "First Letters"),
];

pub struct BatchRename {
    location: Location,
    selected: Vec<String>,
    others: Vec<String>,
    mode: usize,
    case: usize,
    pattern: Entity<InputState>,
    start: Entity<InputState>,
    find: Entity<InputState>,
    with: Entity<InputState>,
    rows: Vec<RenameRow>,
    dialog: DialogSlot,
    _subscriptions: Vec<Subscription>,
}

impl BatchRename {
    fn rule(&self, cx: &App) -> Result<RenameRule, String> {
        Ok(match self.mode {
            0 => {
                let start = self.start.read(cx).value();
                let start = start
                    .trim()
                    .parse::<u64>()
                    .map_err(|_| "“Start counting at” must be a whole number, for example 1.".to_string())?;
                RenameRule::Pattern { pattern: self.pattern.read(cx).value().to_string(), start }
            }
            1 => RenameRule::Replace {
                find: self.find.read(cx).value().to_string(),
                with: self.with.read(cx).value().to_string(),
            },
            _ => RenameRule::Case(CASES[self.case].0),
        })
    }

    fn recompute(&mut self, cx: &mut Context<Self>) {
        self.rows = match self.rule(cx) {
            Ok(rule) => {
                plan_rename_at(&self.selected, &self.others, &rule, crate::files::model::windows_names(&self.location))
            }
            Err(e) => self
                .selected
                .iter()
                .map(|n| RenameRow { old: n.clone(), new: n.clone(), problem: Some(e.clone()) })
                .collect(),
        };
        cx.notify();
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.recompute(cx);
        if !rename_verdict(&self.rows).0 {
            return;
        }
        let mut actions = vec![];
        for row in self.rows.iter().filter(|r| r.changes()) {
            let (Ok(from), Ok(to)) = (self.location.join(&row.old), self.location.join(&row.new)) else {
                report_problem(format!("“{}” cannot be used as a name here. Nothing was renamed.", row.new), cx);
                return;
            };
            actions.push((0, Action::Move { from, to, size: 0 }));
        }
        let label = format!("Rename {} in {}", crate::format::items(actions.len()), display_path(&self.location));
        submit_job_in(JobSpec::batch(label, actions), vec![self.location.clone()], cx);
        close(&self.dialog, window, cx);
    }
}

impl Render for BatchRename {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (muted, danger, border) = (theme.muted_foreground, theme.danger, theme.border);
        let (ok, verdict) = rename_verdict(&self.rows);
        let field = |label: &'static str, input: Input| {
            h_flex()
                .gap_2()
                .child(div().w(px(150.)).flex_shrink_0().text_sm().child(label))
                .child(div().flex_1().child(input))
        };
        let rule = match self.mode {
            0 => v_flex()
                .gap_2()
                .child(field("New name", Input::new(&self.pattern).id("rename-pattern").aria_label("New name pattern").small()))
                .child(field(
                    "Start counting at",
                    Input::new(&self.start).id("rename-start").aria_label("Start counting at").small(),
                ))
                .child(ui::text(
                    "rename-pattern-help",
                    "{name} is the old name without its ending, {ext} the ending, {n} a counter, {n:3} the counter with three digits.",
                )
                .text_xs()
                .text_color(muted)),
            1 => v_flex()
                .gap_2()
                .child(field("Find", Input::new(&self.find).id("rename-find").aria_label("Text to find").small()))
                .child(field(
                    "Replace with",
                    Input::new(&self.with).id("rename-with").aria_label("Text to put in its place").small(),
                ))
                .child(ui::text("rename-replace-help", "Upper and lower case must match. Every place the text occurs is replaced.").text_xs().text_color(muted)),
            _ => v_flex().gap_2().child(
                RadioGroup::horizontal("rename-case")
                    .children(CASES.map(|(_, id, label)| Radio::new(id).label(label)))
                    .selected_index(Some(self.case))
                    .on_change(cx.listener(|this, ix: &usize, _, cx| {
                        this.case = *ix;
                        this.recompute(cx);
                    })),
            ),
        };
        let shown = self.rows.len().min(RENAME_ROWS_SHOWN);
        let rows: Vec<_> = self.rows[..shown]
            .iter()
            .enumerate()
            .map(|(n, row)| {
                let text = match &row.problem {
                    Some(problem) => format!("{} → {}: {problem}", row.old, row.new),
                    None if row.changes() => format!("{} → {}", row.old, row.new),
                    None => format!("{} stays as it is", row.old),
                };
                let id = SharedString::from(format!("rename-row-{n}"));
                // A row that stops the rename has a warning sign, not only the colour.
                if row.problem.is_some() {
                    ui::outcome(id, false, text).text_sm().text_color(danger).into_any_element()
                } else {
                    ui::text(id, text).text_sm().into_any_element()
                }
            })
            .collect();
        v_flex()
            .key_context(keys::DIALOG)
            .on_action(cx.listener(|this, _: &DialogCancel, window, cx| close(&this.dialog, window, cx)))
            .gap_3()
            .child(
                RadioGroup::horizontal("rename-mode")
                    .children(RENAME_MODES.map(|(id, label)| Radio::new(id).label(label)))
                    .selected_index(Some(self.mode))
                    .on_change(cx.listener(|this, ix: &usize, _, cx| {
                        this.mode = *ix;
                        this.recompute(cx);
                    })),
            )
            .child(rule)
            .child(div().text_sm().font_medium().child("Preview"))
            .child(
                div().max_h(px(240.)).border_1().border_color(border).p_2().child(
                    v_flex()
                        .id("rename-preview")
                        .gap_1()
                        .children(rows)
                        .when(self.rows.len() > shown, |this| {
                            this.child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(format!("…and {} more, all checked the same way.", self.rows.len() - shown)),
                            )
                        })
                        .overflow_y_scrollbar(),
                ),
            )
            .child(if ok {
                ui::text("rename-verdict", verdict).text_sm()
            } else {
                ui::outcome("rename-verdict", false, verdict).text_sm().text_color(danger)
            })
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("rename-cancel")
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, window, cx| close(&this.dialog, window, cx))),
                    )
                    .child(
                        Button::new("rename-ok")
                            .primary()
                            .label("Rename")
                            .disabled(!ok)
                            .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
                    ),
            )
    }
}

/// UI-5: rename the selected items by a rule, after looking at the result.
pub fn open_batch_rename(
    location: Location,
    selected: Vec<String>,
    others: Vec<String>,
    window: &mut Window,
    cx: &mut App,
) -> Entity<BatchRename> {
    let dialog: DialogSlot = Rc::new(Cell::new(None));
    let title = SharedString::from(format!("Rename {}", crate::format::items(selected.len())));
    let body = cx.new(|cx| {
        let input = |window: &mut Window, cx: &mut Context<BatchRename>, value: &str, placeholder: &'static str| {
            cx.new(|cx| InputState::new(window, cx).placeholder(placeholder).default_value(value.to_string()))
        };
        let pattern = input(window, cx, "{name} {n:2}.{ext}", "for example Holiday {n:3}.{ext}");
        let start = input(window, cx, "1", "1");
        let find = input(window, cx, "", "text in the names");
        let with = input(window, cx, "", "nothing");
        let subscriptions =
            [&pattern, &start, &find, &with]
                .map(|field| {
                    cx.subscribe_in(field, window, |this: &mut BatchRename, _, event: &InputEvent, window, cx| {
                        match event {
                            InputEvent::Change => this.recompute(cx),
                            InputEvent::PressEnter { .. } => this.submit(window, cx),
                            _ => {}
                        }
                    })
                })
                .into_iter()
                .collect();
        let mut this = BatchRename {
            location,
            selected,
            others,
            mode: 0,
            case: 0,
            pattern,
            start,
            find,
            with,
            rows: vec![],
            dialog: dialog.clone(),
            _subscriptions: subscriptions,
        };
        this.recompute(cx);
        this
    });
    let pattern = body.read(cx).pattern.clone();
    let first = Cell::new(true);
    let shown = body.clone();
    let id = window.open_dialog(cx, move |d, window, cx| {
        if first.replace(false) {
            pattern.update(cx, |state, cx| state.focus(window, cx));
        }
        d.title(title.clone())
            .w(px(640.))
            .overlay_closable(false)
            .keyboard(false)
            .close_button(false)
            .child(shown.clone())
    });
    dialog.set(Some(id));
    body
}

// ---------------------------------------------------------------------------
// Recursive search
// ---------------------------------------------------------------------------

/// How many results are drawn. All of them are counted.
const RESULTS_SHOWN: usize = 300;

#[derive(Debug, Clone, PartialEq)]
pub struct Found {
    pub at: Location,
    /// The path below the folder that was searched.
    pub shown: SharedString,
    pub is_dir: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SearchState {
    Idle,
    Running,
    Finished,
    Stopped,
    Failed(String),
}

enum SearchMsg {
    Found(Vec<Found>, u64),
    Done(u64),
    Failed(String),
}

pub struct Search {
    pane: WeakEntity<FilePane>,
    root: Location,
    input: Entity<InputState>,
    pub state: SearchState,
    pub found: Vec<Found>,
    /// How many names have been looked at.
    pub looked_at: u64,
    abort: Option<tokio::task::AbortHandle>,
    task: Option<Task<()>>,
    dialog: DialogSlot,
    _subscriptions: Vec<Subscription>,
}

impl Search {
    pub fn start(&mut self, cx: &mut Context<Self>) {
        self.stop_work();
        let text = self.input.read(cx).value().to_string();
        let Some(filter) = NameFilter::new(&text) else {
            self.state = SearchState::Failed("Type a name, or part of one, to search for.".into());
            self.found.clear();
            return cx.notify();
        };
        self.found.clear();
        self.looked_at = 0;
        self.state = SearchState::Running;
        let core = Core::get(cx).clone();
        let engine = core.engine.clone();
        let root = self.root.clone();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let work = core.spawn(async move {
            use futures::StreamExt as _;
            let searched: Result<u64, ls_vfs::Error> = async {
                let backend = engine.backend(&root.remote).await?;
                let mut stream = backend.list(&root.path, true);
                let mut seen = 0u64;
                while let Some(batch) = stream.next().await {
                    let batch = batch?;
                    seen += batch.len() as u64;
                    let hits: Vec<Found> = batch
                        .iter()
                        .filter(|e| filter.matches(e.path.name()))
                        .map(|e| Found {
                            shown: e
                                .path
                                .strip_prefix(&root.path)
                                .map(|p| p.as_str().to_string())
                                .unwrap_or_else(|| e.path.as_str().to_string())
                                .into(),
                            at: Location::new(root.remote.clone(), e.path.clone()),
                            is_dir: e.kind == ls_vfs::EntryKind::Dir,
                        })
                        .collect();
                    if tx.send(SearchMsg::Found(hits, seen)).is_err() {
                        break;
                    }
                }
                Ok(seen)
            }
            .await;
            let _ = tx.send(match searched {
                Ok(seen) => SearchMsg::Done(seen),
                Err(e) => SearchMsg::Failed(e.message),
            });
        });
        self.abort = Some(work.abort_handle());
        self.task = Some(cx.spawn(async move |this, cx| {
            while let Some(msg) = rx.recv().await {
                let more = this.update(cx, |this, cx| {
                    match msg {
                        SearchMsg::Found(hits, seen) => {
                            this.found.extend(hits);
                            this.looked_at = seen;
                        }
                        SearchMsg::Done(seen) => {
                            this.looked_at = seen;
                            this.state = SearchState::Finished;
                            this.abort = None;
                        }
                        SearchMsg::Failed(e) => {
                            crate::log::error("files", None, &format!("search in {} failed: {e}", this.root));
                            this.state = SearchState::Failed(format!(
                                "The search stopped: {}. What was found so far is listed. Nothing was changed.",
                                e.trim_end_matches('.')
                            ));
                            this.abort = None;
                        }
                    }
                    cx.notify();
                });
                if more.is_err() {
                    break;
                }
            }
        }));
        cx.notify();
    }

    fn stop_work(&mut self) {
        if let Some(abort) = self.abort.take() {
            abort.abort();
        }
        self.task = None;
    }

    /// Stop looking. What was found stays listed.
    pub fn stop(&mut self, cx: &mut Context<Self>) {
        if self.state == SearchState::Running {
            self.stop_work();
            self.state = SearchState::Stopped;
            cx.notify();
        }
    }

    pub fn status(&self) -> String {
        let found = match self.found.len() {
            0 => "nothing found".to_string(),
            1 => "1 found".to_string(),
            n => format!("{n} found"),
        };
        match &self.state {
            SearchState::Idle => format!("Searches {} and every folder inside it.", display_path(&self.root)),
            SearchState::Running => format!("Searching… {found} so far, {} names looked at.", self.looked_at),
            SearchState::Finished => format!("Finished: {found} in {} names.", self.looked_at),
            SearchState::Stopped => format!("Stopped: {found} in the {} names looked at before.", self.looked_at),
            SearchState::Failed(e) => e.clone(),
        }
    }

    fn open(&mut self, n: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(hit) = self.found.get(n).cloned() else { return };
        self.stop_work();
        if let (Some(folder), Some(pane)) = (hit.at.parent(), self.pane.upgrade()) {
            pane.update(cx, |pane, cx| {
                pane.show_and_select(folder, hit.at.name(), window, cx);
                pane.focus_list(window, cx);
            });
        }
        close(&self.dialog, window, cx);
    }

    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.stop_work();
        close(&self.dialog, window, cx);
    }
}

impl Render for Search {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (muted, danger, border) = (theme.muted_foreground, theme.danger, theme.border);
        let running = self.state == SearchState::Running;
        let failed = matches!(self.state, SearchState::Failed(_));
        let shown = self.found.len().min(RESULTS_SHOWN);
        let results: Vec<_> = self.found[..shown]
            .iter()
            .enumerate()
            .map(|(n, hit)| {
                let kind = if hit.is_dir { "folder" } else { "file" };
                Button::new(SharedString::from(format!("search-result-{n}")))
                    .ghost()
                    .small()
                    .label(hit.shown.clone())
                    .accessibility_label(format!("{}, {kind}. Show it in the list.", hit.shown))
                    .on_click(cx.listener(move |this, _, window, cx| this.open(n, window, cx)))
                    .into_any_element()
            })
            .collect();
        v_flex()
            .key_context(keys::DIALOG)
            .on_action(cx.listener(|this, _: &DialogCancel, window, cx| this.close(window, cx)))
            .gap_3()
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&self.input).id("search-input").aria_label("Name to search for").small()),
                    )
                    .child(if running {
                        Button::new("search-stop")
                            .small()
                            .label("Stop")
                            .on_click(cx.listener(|this, _, _, cx| this.stop(cx)))
                    } else {
                        Button::new("search-start")
                            .small()
                            .primary()
                            .label("Search")
                            .on_click(cx.listener(|this, _, _, cx| this.start(cx)))
                    }),
            )
            .child(h_flex().gap_2().when(running, |this| this.child(Spinner::new().xsmall())).child(if failed {
                ui::outcome("search-status", false, self.status()).text_sm().text_color(danger)
            } else {
                ui::text("search-status", self.status()).text_sm().text_color(muted)
            }))
            .child(
                div().h(px(280.)).border_1().border_color(border).p_1().child(
                    v_flex()
                        .id("search-results")
                        .size_full()
                        .items_start()
                        .children(results)
                        .when(self.found.len() > shown, |this| {
                            this.child(div().p_1().text_xs().text_color(muted).child(format!(
                                "{} more are not listed. Search for a longer name to narrow it down.",
                                self.found.len() - shown
                            )))
                        })
                        .overflow_y_scrollbar(),
                ),
            )
            .child(
                h_flex().gap_2().justify_end().child(
                    Button::new("search-close")
                        .label("Close")
                        .on_click(cx.listener(|this, _, window, cx| this.close(window, cx))),
                ),
            )
    }
}

/// UI-5: look for names in `root` and everything inside it; results arrive as they are found.
pub fn open_search(pane: WeakEntity<FilePane>, root: Location, window: &mut Window, cx: &mut App) -> Entity<Search> {
    let dialog: DialogSlot = Rc::new(Cell::new(None));
    let title = SharedString::from(format!("Search in {}", crate::files::model::place_label(&root)));
    let input = cx.new(|cx| InputState::new(window, cx).placeholder("Name or part of it (* and ? allowed)"));
    let body = cx.new(|cx| {
        let on_input = cx.subscribe(&input, |this: &mut Search, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.start(cx);
            }
        });
        Search {
            pane,
            root,
            input: input.clone(),
            state: SearchState::Idle,
            found: vec![],
            looked_at: 0,
            abort: None,
            task: None,
            dialog: dialog.clone(),
            _subscriptions: vec![on_input],
        }
    });
    let first = Cell::new(true);
    let shown = body.clone();
    let id = window.open_dialog(cx, move |d, window, cx| {
        if first.replace(false) {
            input.update(cx, |state, cx| state.focus(window, cx));
        }
        d.title(title.clone())
            .w(px(640.))
            .overlay_closable(false)
            .keyboard(false)
            .close_button(false)
            .child(shown.clone())
    });
    dialog.set(Some(id));
    body
}

// ---------------------------------------------------------------------------
// Quick preview
// ---------------------------------------------------------------------------

/// How many lines of a text preview are drawn.
const LINES_SHOWN: usize = 1500;

pub enum PreviewState {
    Loading,
    Text {
        lines: Vec<SharedString>,
        note: Option<String>,
    },
    Picture(Arc<Image>),
    /// Why there is nothing to see.
    Nothing(String),
}

pub struct Preview {
    pub state: PreviewState,
    close_focus: gpui_kit::FocusHandle,
    dialog: DialogSlot,
    _task: Option<Task<()>>,
}

enum Fetched {
    Bytes(Vec<u8>, u64),
    Failed(String),
}

impl Preview {
    fn show(&mut self, plan: &PreviewPlan, fetched: Fetched) {
        self.state = match (plan, fetched) {
            (_, Fetched::Failed(e)) => PreviewState::Nothing(format!(
                "The file could not be read for a preview: {}. Nothing was changed.",
                e.trim_end_matches('.')
            )),
            (PreviewPlan::Picture(kind), Fetched::Bytes(bytes, _)) => {
                let format = match kind {
                    PictureKind::Png => ImageFormat::Png,
                    PictureKind::Jpeg => ImageFormat::Jpeg,
                    PictureKind::Gif => ImageFormat::Gif,
                    PictureKind::Webp => ImageFormat::Webp,
                    PictureKind::Bmp => ImageFormat::Bmp,
                };
                PreviewState::Picture(Arc::new(Image::from_bytes(format, bytes)))
            }
            (PreviewPlan::Text { whole, .. }, Fetched::Bytes(bytes, size)) => match as_text(&bytes) {
                Some(text) => {
                    let all: Vec<&str> = text.lines().collect();
                    let cut_lines = all.len() > LINES_SHOWN;
                    let note = if !*whole {
                        Some(format!(
                            "Too large to preview whole: this is the first {} of {}.",
                            crate::format::human(bytes.len() as u64),
                            crate::format::human(size)
                        ))
                    } else if cut_lines {
                        Some(format!("The first {LINES_SHOWN} of {} lines.", all.len()))
                    } else {
                        None
                    };
                    PreviewState::Text {
                        lines: all.into_iter().take(LINES_SHOWN).map(|l| l.replace('\t', "    ").into()).collect(),
                        note,
                    }
                }
                None => PreviewState::Nothing(
                    "This is not a text file or a picture the app can show. Copy it to this computer to open it."
                        .into(),
                ),
            },
            (PreviewPlan::No(why), _) => PreviewState::Nothing(why.clone()),
        };
    }
}

impl Render for Preview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (muted, border) = (theme.muted_foreground, theme.border);
        let body = match &self.state {
            PreviewState::Loading => h_flex()
                .gap_2()
                .child(Spinner::new().small())
                .child(ui::text("preview-loading", "Reading the file…").text_sm())
                .into_any_element(),
            PreviewState::Nothing(why) => ui::text("preview-nothing", why.clone()).text_sm().into_any_element(),
            PreviewState::Picture(image) => ui::region("preview-picture")
                .role(gpui_kit::Role::Image)
                .aria_label("The picture")
                .flex()
                .justify_center()
                .child(img(image.clone()).max_w(px(640.)).max_h(px(420.)).object_fit(ObjectFit::Contain))
                .into_any_element(),
            PreviewState::Text { lines, note } => v_flex()
                .gap_2()
                .children(note.clone().map(|n| ui::text("preview-note", n).text_xs().text_color(muted)))
                .child(
                    div().h(px(380.)).border_1().border_color(border).p_2().child(
                        v_flex()
                            .id("preview-text")
                            .size_full()
                            .text_xs()
                            .font_family("monospace")
                            .children(lines.iter().enumerate().map(|(n, line)| {
                                ui::text(SharedString::from(format!("preview-line-{n}")), line.clone()).min_h(px(16.))
                            }))
                            .overflow_y_scrollbar(),
                    ),
                )
                .into_any_element(),
        };
        v_flex()
            .key_context(keys::DIALOG)
            .on_action(cx.listener(|this, _: &DialogCancel, window, cx| close(&this.dialog, window, cx)))
            // Space closes the preview again, as it opened it.
            .on_action(cx.listener(|this, _: &keys::QuickPreview, window, cx| close(&this.dialog, window, cx)))
            .gap_3()
            .child(body)
            .child(
                h_flex().justify_end().child(
                    Button::new("preview-close")
                        .primary()
                        .label("Close")
                        .track_focus(&self.close_focus)
                        .on_click(cx.listener(|this, _, window, cx| close(&this.dialog, window, cx))),
                ),
            )
    }
}

/// UI-5: show a text file or a picture without copying it. Only the part that
/// is shown is fetched, through the storage's own range read.
pub fn open_preview(target: Location, size: u64, is_dir: bool, window: &mut Window, cx: &mut App) -> Entity<Preview> {
    let dialog: DialogSlot = Rc::new(Cell::new(None));
    let title = SharedString::from(format!("Preview of “{}”", target.name()));
    let plan = preview_plan(target.name(), size, is_dir);
    let close_focus = cx.focus_handle();
    let body = cx.new(|cx| {
        let mut this = Preview {
            state: PreviewState::Loading,
            close_focus: close_focus.clone(),
            dialog: dialog.clone(),
            _task: None,
        };
        let wanted = match &plan {
            PreviewPlan::No(_) => None,
            PreviewPlan::Picture(_) => Some(u64::MAX),
            PreviewPlan::Text { bytes, .. } => Some(*bytes),
        };
        match wanted {
            None => this.show(&plan, Fetched::Bytes(vec![], size)),
            Some(wanted) => {
                let core = Core::get(cx).clone();
                let engine = core.engine.clone();
                let asked = target.clone();
                let work = core.spawn(async move {
                    use futures::StreamExt as _;
                    let backend = engine.backend(&asked.remote).await?;
                    // The size in the list may be stale; the storage says what is there now.
                    let entry = backend.stat(&asked.path).await?;
                    let end = entry.size.min(wanted);
                    let mut out = Vec::with_capacity(end as usize);
                    if end > 0 {
                        let pin = ls_vfs::VersionPin::from_entry(&entry);
                        let mut stream = backend.read_range(&asked.path, 0..end, &pin).await?;
                        while let Some(chunk) = stream.next().await {
                            out.extend_from_slice(&chunk?);
                        }
                    }
                    Ok::<_, ls_vfs::Error>((out, entry.size))
                });
                this._task = Some(cx.spawn(async move |this, cx| {
                    let fetched = match work.await {
                        Ok(Ok((bytes, size))) => {
                            // A picture that grew past the limit since it was listed is not shown.
                            if matches!(plan, PreviewPlan::Picture(_)) && size > super::tools::IMAGE_PREVIEW_BYTES {
                                Fetched::Failed("it is now too large to preview".into())
                            } else {
                                Fetched::Bytes(bytes, size)
                            }
                        }
                        Ok(Err(e)) => Fetched::Failed(e.message),
                        Err(e) => Fetched::Failed(e.to_string()),
                    };
                    let _ = this.update(cx, |this: &mut Preview, cx| {
                        this.show(&plan, fetched);
                        cx.notify();
                    });
                }));
            }
        }
        this
    });
    let first = Cell::new(true);
    let shown = body.clone();
    let id = window.open_dialog(cx, move |d, window, cx| {
        if first.replace(false) {
            close_focus.focus(window, cx);
        }
        d.title(title.clone())
            .w(px(720.))
            .overlay_closable(true)
            .keyboard(false)
            .close_button(false)
            .child(shown.clone())
    });
    dialog.set(Some(id));
    body
}

// ---------------------------------------------------------------------------
// Share links (UI-6)
// ---------------------------------------------------------------------------

/// A link made in this session.
#[derive(Debug, Clone, PartialEq)]
pub struct SharedLink {
    pub name: String,
    pub at: String,
    pub link: String,
    /// When it stops working, in milliseconds since 1970.
    pub expires_ms: i64,
}

/// The links made since the app started. They are not kept on disk: a link is a secret.
#[derive(Default)]
pub struct SharedLinks(pub Vec<SharedLink>);

impl Global for SharedLinks {}

pub fn expiry_text(expires_ms: i64, now_ms: i64) -> String {
    let when = crate::format::date(Some(expires_ms));
    let left = expires_ms - now_ms;
    if left <= 0 {
        format!("Expired {when}")
    } else {
        let hours = left as f64 / 3_600_000.0;
        let about = if hours >= 47.5 {
            format!("{} days", (hours / 24.0).round() as i64)
        } else if hours >= 1.0 {
            let h = hours.round() as i64;
            if h == 1 { "1 hour".to_string() } else { format!("{h} hours") }
        } else {
            let m = ((left as f64) / 60_000.0).ceil() as i64;
            if m == 1 { "1 minute".to_string() } else { format!("{m} minutes") }
        };
        format!("Expires {when} (in about {about})")
    }
}

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

struct LinksBody {
    /// Which link of the session is the one just made, if the dialog opened for one.
    fresh: Option<usize>,
    copied: Option<usize>,
    close_focus: gpui_kit::FocusHandle,
    dialog: DialogSlot,
}

impl Render for LinksBody {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (muted, border) = (theme.muted_foreground, theme.border);
        let links = cx.try_global::<SharedLinks>().map(|l| l.0.clone()).unwrap_or_default();
        let now = now_ms();
        let mut list = v_flex().gap_3();
        // Newest first; the one just made on top.
        for (n, link) in links.iter().enumerate().rev() {
            let copied = self.copied == Some(n);
            let text = link.link.clone();
            list = list.child(
                v_flex()
                    .gap_1()
                    .p_2()
                    .border_1()
                    .border_color(border)
                    .child(
                        ui::text(
                            SharedString::from(format!("link-{n}-name")),
                            if self.fresh == Some(n) {
                                format!("{} (just made)", link.name)
                            } else {
                                link.name.clone()
                            },
                        )
                        .text_sm()
                        .font_medium(),
                    )
                    .child(
                        ui::text(SharedString::from(format!("link-{n}-at")), link.at.clone())
                            .text_xs()
                            .text_color(muted),
                    )
                    .child(
                        ui::text(SharedString::from(format!("link-{n}-expiry")), expiry_text(link.expires_ms, now))
                            .text_sm(),
                    )
                    .child(
                        ui::text(SharedString::from(format!("link-{n}-link")), link.link.clone()).text_xs().min_w_0(),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Button::new(SharedString::from(format!("link-{n}-copy")))
                                    .small()
                                    .label("Copy link")
                                    .accessibility_label(format!("Copy the link to {}", link.name))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                                        this.copied = Some(n);
                                        cx.notify();
                                    })),
                            )
                            .children(copied.then(|| {
                                ui::text(SharedString::from(format!("link-{n}-copied")), "Copied.")
                                    .text_sm()
                                    .text_color(muted)
                            })),
                    ),
            );
        }
        v_flex()
            .key_context(keys::DIALOG)
            .on_action(cx.listener(|this, _: &DialogCancel, window, cx| close(&this.dialog, window, cx)))
            .gap_3()
            .child(
                ui::text(
                    "links-help",
                    if links.is_empty() {
                        "No link has been made since the app started. Select a file on a storage that can share, then choose “Share link…”."
                    } else {
                        "Anyone who has a link can download that file until the link expires. A link cannot be taken back before then. This list is forgotten when the app closes; the links keep working until they expire."
                    },
                )
                .text_sm(),
            )
            .child(div().max_h(px(380.)).child(v_flex().id("links-list").child(list).overflow_y_scrollbar()))
            .child(
                h_flex().justify_end().child(
                    Button::new("links-close")
                        .primary()
                        .label("Close")
                        .track_focus(&self.close_focus)
                        .on_click(cx.listener(|this, _, window, cx| close(&this.dialog, window, cx))),
                ),
            )
    }
}

/// Remember a link that was just made and show it with its expiry.
pub fn add_shared_link(link: SharedLink, window: &mut Window, cx: &mut App) {
    let links = cx.default_global::<SharedLinks>();
    links.0.push(link);
    let fresh = links.0.len() - 1;
    open_links(Some(fresh), window, cx);
}

/// UI-6: the links made in this session, each with its expiry and a copy button.
pub fn open_links(fresh: Option<usize>, window: &mut Window, cx: &mut App) {
    let dialog: DialogSlot = Rc::new(Cell::new(None));
    let close_focus = cx.focus_handle();
    let body = cx.new(|_| LinksBody { fresh, copied: None, close_focus: close_focus.clone(), dialog: dialog.clone() });
    let first = Cell::new(true);
    let id = window.open_dialog(cx, move |d, window, cx| {
        if first.replace(false) {
            close_focus.focus(window, cx);
        }
        d.title("Share links of this session")
            .w(px(640.))
            .overlay_closable(true)
            .keyboard(false)
            .close_button(false)
            .child(body.clone())
    });
    dialog.set(Some(id));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_expiry_is_a_time_and_how_long_is_left() {
        let now = 1_700_000_000_000;
        let hour = 3_600_000;
        let text = expiry_text(now + 24 * hour, now);
        assert!(text.starts_with("Expires 20") && text.ends_with("(in about 24 hours)"), "{text}");
        assert!(expiry_text(now + hour, now).ends_with("(in about 1 hour)"));
        assert!(expiry_text(now + 168 * hour, now).ends_with("(in about 7 days)"));
        assert!(expiry_text(now + 90_000, now).ends_with("(in about 2 minutes)"));
        assert!(expiry_text(now - 1, now).starts_with("Expired 20"));
    }
}
