//! Compare, look at the plan, change it, then synchronize (SYNC-6).

use super::center::{SyncCenter, run_options};
use super::model::{
    ROW_FILTERS, RowFilter, RunDecision, action_text, decide_run, redirect, report_lines, size_text, totals_lines,
    visible_rows, what_differs,
};
use crate::bridge::Core;
use crate::files::model::display_path;
use crate::keys;
use crate::ui;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::DialogId;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::table::{Column, DataTable, TableDelegate, TableEvent, TableState};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, StyledExt as _, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, ClickEvent, Context, Div, Entity, EventEmitter, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, Stateful, StatefulInteractiveElement as _, Styled as _, Subscription,
    Task, Window, div, px,
};
use ls_sync::{CompareOptions, Direction, GuardStop, Plan, ScanProgress, Stage, SyncError, SyncJob, SyncReport};
use std::cell::Cell;
use std::collections::BTreeSet;
use std::rc::Rc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

// ---------------------------------------------------------------------------
// The table of plan rows
// ---------------------------------------------------------------------------

pub struct PlanTable {
    pub plans: Vec<Plan>,
    /// Which folder pair is shown.
    pub pair: usize,
    pub filter: RowFilter,
    /// Plan row numbers that pass the filter, in plan order.
    visible: Vec<u32>,
    /// Selected plan row numbers of the pair shown.
    pub selected: BTreeSet<u32>,
    /// Where a shift-click range starts (a position in `visible`).
    anchor: Option<usize>,
    /// No more changes: the plan is being carried out, or was.
    pub locked: bool,
    /// Why the last change of direction could not be applied to some row.
    pub problem: Option<String>,
}

const COLUMNS: [(&str, &str, f32); 6] = [
    ("path", "File or folder", 300.),
    ("change", "Change", 110.),
    ("action", "What will happen", 210.),
    ("differs", "What differs", 170.),
    ("left", "Left size", 90.),
    ("right", "Right size", 90.),
];

impl PlanTable {
    fn new() -> Self {
        Self {
            plans: vec![],
            pair: 0,
            filter: RowFilter::All,
            visible: vec![],
            selected: BTreeSet::new(),
            anchor: None,
            locked: false,
            problem: None,
        }
    }

    pub fn plan(&self) -> Option<&Plan> {
        self.plans.get(self.pair)
    }

    fn reindex(&mut self) {
        self.visible = self.plan().map(|p| visible_rows(p, self.filter)).unwrap_or_default();
    }

    pub fn set_plans(&mut self, plans: Vec<Plan>) {
        self.plans = plans;
        self.pair = 0;
        self.selected.clear();
        self.anchor = None;
        self.locked = false;
        self.problem = None;
        self.reindex();
    }

    pub fn show_pair(&mut self, pair: usize) {
        if pair < self.plans.len() && pair != self.pair {
            self.pair = pair;
            self.selected.clear();
            self.anchor = None;
            self.reindex();
        }
    }

    pub fn set_filter(&mut self, filter: RowFilter) {
        self.filter = filter;
        self.anchor = None;
        self.reindex();
    }

    pub fn visible(&self) -> &[u32] {
        &self.visible
    }

    /// SYNC-6: change what happens to these rows; the totals follow.
    pub fn set_direction(&mut self, rows: Vec<u32>, direction: Direction) {
        if self.locked {
            return;
        }
        let pair = self.pair;
        let Some(plan) = self.plans.get_mut(pair) else { return };
        let (_, problem) = redirect(plan, rows, direction);
        self.problem = problem;
        self.reindex();
    }

    fn click(&mut self, position: usize, row: u32, toggle: bool, extend: bool) {
        if toggle {
            if !self.selected.remove(&row) {
                self.selected.insert(row);
            }
            self.anchor = Some(position);
        } else if extend {
            let from = self.anchor.unwrap_or(position).min(self.visible.len().saturating_sub(1));
            let (a, b) = (from.min(position), from.max(position));
            self.selected = self.visible[a..=b.min(self.visible.len() - 1)].iter().copied().collect();
        } else {
            self.selected = BTreeSet::from([row]);
            self.anchor = Some(position);
        }
    }
}

impl TableDelegate for PlanTable {
    fn columns_count(&self, _: &App) -> usize {
        COLUMNS.len()
    }

    fn rows_count(&self, _: &App) -> usize {
        self.visible.len()
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        let (key, name, width) = COLUMNS[col_ix];
        let column = Column::new(key, name).width(px(width));
        if key == "left" || key == "right" { column.text_right() } else { column }
    }

    fn render_tr(&mut self, row_ix: usize, _: &mut Window, cx: &mut Context<TableState<Self>>) -> Stateful<Div> {
        let Some(&row) = self.visible.get(row_ix) else { return div().id(("plan-row-gone", row_ix)) };
        let selected = self.selected.contains(&row);
        let active = cx.theme().table_active;
        div()
            .id(SharedString::from(format!("plan-row-{row}")))
            .aria_selected(selected)
            .when(selected, |this| this.bg(active))
            .on_click(cx.listener(move |table, event: &ClickEvent, _, cx| {
                let modifiers = event.modifiers();
                // A plain click (and the arrow keys) arrive as the table's own row selection.
                if modifiers.secondary(cx) || modifiers.shift {
                    table.delegate_mut().click(row_ix, row, modifiers.secondary(cx), modifiers.shift);
                    cx.notify();
                }
            }))
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let (Some(&ix), Some(plan)) = (self.visible.get(row_ix), self.plan()) else {
            return div().into_any_element();
        };
        let Some(row) = plan.rows().get(ix as usize) else { return div().into_any_element() };
        let theme = cx.theme();
        match COLUMNS[col_ix].0 {
            // UI-17: a selected row has a check mark, not only a tint.
            "path" => h_flex()
                .gap_1()
                .min_w_0()
                .when(self.selected.contains(&ix), |this| this.child(Icon::new(IconName::Check).small()))
                .child(div().min_w_0().truncate().child(row.path().to_string()))
                .into_any_element(),
            // A blocked or conflicting row has a warning sign as well as the warning colour.
            "differs" => h_flex()
                .gap_1()
                .min_w_0()
                .when(row.is_blocked() || row.conflict, |this| {
                    this.text_color(theme.warning).child(Icon::new(IconName::TriangleAlert).small())
                })
                .child(div().min_w_0().truncate().child(what_differs(row)))
                .into_any_element(),
            "action" => ui::text(SharedString::from(format!("row-{ix}-action")), action_text(row))
                .min_w_0()
                .truncate()
                .into_any_element(),
            "left" => div().child(size_text(row.left_size())).into_any_element(),
            "right" => div().child(size_text(row.right_size())).into_any_element(),
            _ => {
                let disabled = self.locked || row.is_blocked();
                let button = |name: &str, label: &'static str, tip: &'static str, direction: Direction| {
                    Button::new(SharedString::from(format!("row-{ix}-{name}")))
                        .ghost()
                        .xsmall()
                        .label(label)
                        .tooltip(tip)
                        .accessibility_label(tip)
                        // The keys L, N and R do this for the selected rows; Tab skips these.
                        .tab_stop(false)
                        .disabled(disabled)
                        .on_click(cx.listener(move |table, _, _, cx| {
                            table.delegate_mut().set_direction(vec![ix], direction);
                            cx.notify();
                        }))
                };
                h_flex()
                    .gap_1()
                    .child(button("left", "←", "Make the left side match the right for this item", Direction::Left))
                    .child(button("none", "–", "Leave this item alone", Direction::None))
                    .child(button("right", "→", "Make the right side match the left for this item", Direction::Right))
                    .into_any_element()
            }
        }
    }

    fn cell_label(&self, row_ix: usize, col_ix: usize, _: &App) -> Option<SharedString> {
        let row = self.plan()?.rows().get(*self.visible.get(row_ix)? as usize)?;
        Some(match COLUMNS[col_ix].0 {
            "path" => row.path().to_string().into(),
            "differs" => what_differs(row).into(),
            "action" => action_text(row).into(),
            "left" => size_text(row.left_size()).into(),
            "right" => size_text(row.right_size()).into(),
            _ => return None,
        })
    }

    fn row_label(&self, row_ix: usize, _: &App) -> Option<SharedString> {
        let ix = *self.visible.get(row_ix)?;
        let row = self.plan()?.rows().get(ix as usize)?;
        let selected = if self.selected.contains(&ix) { ", selected" } else { "" };
        Some(format!("{}: {}{selected}", row.path(), action_text(row)).into())
    }

    fn render_empty(&mut self, _: &mut Window, cx: &mut Context<TableState<Self>>) -> impl IntoElement {
        let text = if self.filter == RowFilter::All {
            "The two folders are in step. There is nothing to do."
        } else {
            "No differences of this kind."
        };
        ui::text("plan-empty", text)
            .h_flex()
            .size_full()
            .justify_center()
            .text_sm()
            .text_color(cx.theme().muted_foreground)
    }
}

// ---------------------------------------------------------------------------
// The safety-guard dialog (SYNC-8)
// ---------------------------------------------------------------------------

type OnDelete = Rc<dyn Fn(&mut Window, &mut App)>;

struct GuardBody {
    text: SharedString,
    on_delete: OnDelete,
    dialog: Rc<Cell<Option<DialogId>>>,
    /// Cancel has the keyboard from the start, so Enter and Space cancel.
    cancel_focus: gpui_kit::FocusHandle,
}

impl GuardBody {
    fn close(&self, window: &mut Window, cx: &mut App) {
        if let Some(id) = self.dialog.get() {
            window.close_dialog_by_id(id, cx);
        }
    }
}

impl Render for GuardBody {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .gap_3()
            .child(ui::text("guard-message", self.text.clone()).text_sm())
            .child(div().text_sm().child("Nothing has been changed so far."))
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    // UI-17: reachable with Tab, but never where the keyboard starts and
                    // never what Enter or Escape does when the dialog opens.
                    .child(Button::new("guard-delete-anyway").danger().label("Delete anyway").on_click(cx.listener(
                        |this, _, window, cx| {
                            this.close(window, cx);
                            (this.on_delete)(window, cx);
                        },
                    )))
                    .child(
                        Button::new("guard-cancel")
                            .primary()
                            .label("Cancel")
                            .track_focus(&self.cancel_focus)
                            .on_click(cx.listener(|this, _, window, cx| this.close(window, cx))),
                    ),
            )
    }
}

/// A safety guard would stop the run. Only "Delete anyway" calls `on_delete`.
pub fn open_guard_dialog(
    stop: &GuardStop,
    window: &mut Window,
    cx: &mut App,
    on_delete: impl Fn(&mut Window, &mut App) + 'static,
) {
    let dialog = Rc::new(Cell::new(None));
    let cancel_focus = cx.focus_handle();
    let body = cx.new(|_| GuardBody {
        text: stop.to_string().into(),
        on_delete: Rc::new(on_delete),
        dialog: dialog.clone(),
        cancel_focus: cancel_focus.clone(),
    });
    let first = Cell::new(true);
    let id = window.open_dialog(cx, move |d, window, cx| {
        if first.replace(false) {
            cancel_focus.focus(window, cx);
        }
        // Escape closes the dialog, which is the same as Cancel: only the
        // "Delete anyway" button, pressed on purpose, lets the run go on.
        d.title("Stopped before deleting")
            .overlay_closable(false)
            .keyboard(true)
            .close_button(false)
            .child(body.clone())
    });
    dialog.set(Some(id));
}

// ---------------------------------------------------------------------------
// The preview page
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Comparing,
    /// The plan is on screen and can be changed.
    Ready,
    Running,
    /// The run is over; the report is on screen.
    Done,
    /// Comparing did not produce a plan.
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewEvent {
    Close,
}

pub struct Preview {
    center: Entity<SyncCenter>,
    job: SyncJob,
    pub table: Entity<TableState<PlanTable>>,
    phase: Phase,
    message: Option<(bool, SharedString)>,
    progress: Option<ScanProgress>,
    cancel: Option<CancellationToken>,
    reports: Vec<SyncReport>,
    work: Option<Task<()>>,
    progress_task: Option<Task<()>>,
    /// UI-17: has the keyboard when no control of the preview does, so its keys keep working.
    focus: gpui_kit::FocusHandle,
    /// The phase changed: the control that had the keyboard may be gone.
    refocus: bool,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<PreviewEvent> for Preview {}

pub fn progress_text(p: Option<&ScanProgress>) -> String {
    match p {
        None => "Connecting…".into(),
        Some(p) => match p.stage {
            Stage::Scanning => {
                format!("Reading the folders: {} items on the left, {} on the right", p.left_entries, p.right_entries)
            }
            Stage::Matching => "Comparing the two lists…".into(),
            Stage::ComparingContent => {
                format!("Comparing file contents: {} of {}", p.content_done, p.content_total)
            }
            Stage::Done => "Preparing the preview…".into(),
        },
    }
}

impl Preview {
    pub fn new(job: SyncJob, center: Entity<SyncCenter>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let table = cx.new(|cx| {
            TableState::new(PlanTable::new(), window, cx)
                .select_on_modifier_click(false)
                .col_selectable(false)
                .sortable(false)
        });
        // UI-17: the arrow keys (and a plain click) select the row they land on.
        let on_select = cx.subscribe(&table, |_, table, event: &TableEvent, cx| {
            if let TableEvent::SelectRow(position) = event {
                table.update(cx, |t, cx| {
                    let d = t.delegate_mut();
                    if let Some(&row) = d.visible.get(*position) {
                        d.click(*position, row, false, false);
                    }
                    cx.notify();
                });
            }
        });
        // Totals and chips follow every change made in the table.
        let on_table = cx.observe(&table, |_, _, cx| cx.notify());
        let mut this = Self {
            center,
            job,
            table,
            phase: Phase::Comparing,
            message: None,
            progress: None,
            cancel: None,
            reports: vec![],
            work: None,
            progress_task: None,
            focus: cx.focus_handle(),
            refocus: true,
            _subscriptions: vec![on_table, on_select],
        };
        this.compare(cx);
        this
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }

    pub fn job_name(&self) -> &str {
        &self.job.name
    }

    fn fail(&mut self, text: impl Into<SharedString>, cx: &mut Context<Self>) {
        let text = text.into();
        crate::log::error("sync", None, &format!("{}: {text}", self.job.name));
        self.phase = Phase::Failed;
        self.refocus = true;
        self.message = Some((false, text));
        cx.notify();
    }

    pub fn compare(&mut self, cx: &mut Context<Self>) {
        self.reports.clear();
        self.message = None;
        self.progress = None;
        let state = match self.center.update(cx, |c, cx| c.state_db(cx)) {
            Ok(state) => state,
            Err(e) => return self.fail(format!("The synchronization database could not be opened: {e}. Nothing was changed. Close any other copy of Lumiere Sync that may be using it, then compare again."), cx),
        };
        let cancel = CancellationToken::new();
        let (tx, mut rx) = tokio::sync::watch::channel(None::<ScanProgress>);
        let core = Core::get(cx).clone();
        let (engine, job, token) = (core.engine.clone(), self.job.clone(), cancel.clone());
        let work = core.spawn_pinned(move || async move {
            let progress = move |p: &ScanProgress| {
                let _ = tx.send(Some(*p));
            };
            ls_sync::plan_job(&engine, &job, Some(&state), &CompareOptions::default(), &progress, &token).await
        });
        self.phase = Phase::Comparing;
        self.refocus = true;
        self.cancel = Some(cancel);
        self.progress_task = Some(cx.spawn(async move |this, cx| {
            while rx.changed().await.is_ok() {
                let latest = *rx.borrow_and_update();
                let alive = this.update(cx, |this, cx| {
                    this.progress = latest;
                    cx.notify();
                });
                if alive.is_err() {
                    break;
                }
                cx.background_executor().timer(Duration::from_millis(100)).await;
            }
        }));
        self.work = Some(cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(result) => this.compared(result, cx),
                Err(e) => this.fail(
                    format!("Comparing stopped unexpectedly ({e}). Nothing was changed. Press “Compare again”."),
                    cx,
                ),
            });
        }));
        cx.notify();
    }

    fn compared(&mut self, result: Result<Vec<Plan>, SyncError>, cx: &mut Context<Self>) {
        self.cancel = None;
        self.progress_task = None;
        match result {
            Ok(plans) => {
                self.table.update(cx, |table, cx| {
                    table.delegate_mut().set_plans(plans);
                    cx.notify();
                });
                self.phase = Phase::Ready;
                self.refocus = true;
                cx.notify();
            }
            Err(SyncError::Cancelled) => self.fail("Comparing was stopped. Nothing was changed.", cx),
            Err(e) => self.fail(
                format!("The folders could not be compared: {}. Nothing was changed. Check that both folders open on the Files page, then press “Compare again”.", e.to_string().trim_end_matches('.')),
                cx,
            ),
        }
    }

    fn cancel_compare(&mut self, cx: &mut Context<Self>) {
        if let Some(cancel) = &self.cancel {
            cancel.cancel();
            cx.notify();
        }
    }

    /// Change the direction of the selected rows.
    pub fn redirect_selection(&mut self, direction: Direction, cx: &mut Context<Self>) {
        self.table.update(cx, |table, cx| {
            let d = table.delegate_mut();
            let rows: Vec<u32> = d.selected.iter().copied().collect();
            d.set_direction(rows, direction);
            cx.notify();
        });
    }

    /// "Synchronize" was pressed. `confirmed`: the person chose "Delete anyway" for this plan.
    pub fn synchronize(&mut self, confirmed: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.phase != Phase::Ready {
            return;
        }
        let decision = decide_run(&self.table.read(cx).delegate().plans, &self.job, confirmed);
        match decision {
            RunDecision::NothingToDo => {
                self.message = Some((true, "There is nothing to do: no item is set to be copied or deleted.".into()));
                cx.notify();
            }
            RunDecision::AskGuard(stop) => {
                let this = cx.entity();
                open_guard_dialog(&stop, window, cx, move |window, cx| {
                    this.update(cx, |this, cx| this.synchronize(true, window, cx));
                });
            }
            RunDecision::Run { override_guard } => self.run(override_guard, window, cx),
        }
    }

    fn run(&mut self, override_guard: bool, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.job.name.clone();
        let state = match self.center.update(cx, |c, cx| c.state_db(cx)) {
            Ok(state) => state,
            Err(e) => {
                self.message = Some((false, format!("The synchronization database could not be opened: {e}. Nothing was changed. Close any other copy of Lumiere Sync that may be using it, then compare again.").into()));
                return cx.notify();
            }
        };
        if !self.center.update(cx, |c, cx| c.begin_run(&name, cx)) {
            self.message = Some((
                false,
                "This job is running by itself right now. Wait for it to finish, then compare again.".into(),
            ));
            return cx.notify();
        }
        let plans = self.table.update(cx, |table, cx| {
            table.delegate_mut().locked = true;
            cx.notify();
            table.delegate().plans.clone()
        });
        let core = Core::get(cx).clone();
        let (engine, job) = (core.engine.clone(), self.job.clone());
        let options = run_options(&core.paths, override_guard);
        let work = core.spawn_pinned(move || async move {
            let mut reports = vec![];
            for plan in &plans {
                match ls_sync::run(&engine, &job, plan, Some(&state), &options).await {
                    Ok(report) => reports.push(report),
                    Err(e) => return (reports, Some(e)),
                }
            }
            (reports, None)
        });
        self.phase = Phase::Running;
        self.refocus = true;
        self.message = None;
        let center = self.center.clone();
        // Detached: the job must be released even if this page is closed meanwhile.
        cx.spawn_in(window, async move |this, cx| {
            let outcome = work.await;
            center.update(cx, |c, cx| c.end_run(&name, cx));
            let _ = this.update(cx, |this, cx| match outcome {
                Ok((reports, error)) => this.ran(reports, error, cx),
                Err(e) => this.ran(vec![], Some(SyncError::Config(format!("the run stopped unexpectedly ({e})"))), cx),
            });
        })
        .detach();
        cx.notify();
    }

    fn ran(&mut self, reports: Vec<SyncReport>, error: Option<SyncError>, cx: &mut Context<Self>) {
        self.reports = reports;
        self.phase = Phase::Done;
        self.refocus = true;
        self.message = match error {
            None if self.reports.iter().all(|r| r.is_complete() && r.unresolved_conflicts == 0 && r.blocked == 0) => {
                Some((true, "Synchronized. Everything that was planned is done.".into()))
            }
            None => Some((
                false,
                "Synchronized, but not everything went through. What was finished is kept; the list below says what was not. Compare again to see what is left.".into(),
            )),
            // SYNC-14: another instance holds the lock. There is no way around it from here.
            Some(SyncError::Locked(held)) => Some((false, format!("{held} Nothing was changed there.").into())),
            Some(SyncError::Guard(stop)) => Some((false, format!("{stop} Nothing was changed.").into())),
            Some(SyncError::Cancelled) => {
                Some((false, "The synchronization was stopped. Finished files are kept.".into()))
            }
            Some(e) => Some((
                false,
                format!(
                    "The synchronization stopped: {}. Files that were finished are kept and nothing is half-written. Compare again to see what is left.",
                    e.to_string().trim_end_matches('.')
                )
                .into(),
            )),
        };
        if let Some((false, text)) = &self.message {
            crate::log::error("sync", None, &format!("{}: {text}", self.job.name));
        }
        cx.notify();
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        if let Some(cancel) = &self.cancel {
            cancel.cancel();
        }
        cx.emit(PreviewEvent::Close);
    }

    fn render_plan(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let (muted, warning, border) = (theme.muted_foreground, theme.warning, theme.border);
        let d = self.table.read(cx).delegate();
        let Some(plan) = d.plan() else { return v_flex().into_any_element() };
        let totals = totals_lines(plan.totals(), plan.equal_files).join("  ·  ");
        let warnings = plan.warnings();
        let (filter, pair, pairs, locked) = (d.filter, d.pair, d.plans.len(), d.locked);
        let selected = d.selected.len();
        let problem = d.problem.clone();
        let counts: Vec<usize> =
            ROW_FILTERS.iter().map(|(f, ..)| plan.rows().iter().filter(|r| f.accepts(r)).count()).collect();
        let sides = format!("Left: {}    Right: {}", display_path(&plan.pair.left), display_path(&plan.pair.right));

        let pair_chips = (pairs > 1).then(|| {
            h_flex().gap_1().flex_wrap().children((0..pairs).map(|n| {
                let chip = Button::new(("pair", n)).small().label(format!("Folder pair {}", n + 1));
                let chip = if n == pair { chip.primary() } else { chip.ghost() };
                chip.on_click(cx.listener(move |this, _, _, cx| {
                    this.table.update(cx, |t, cx| {
                        t.delegate_mut().show_pair(n);
                        cx.notify();
                    });
                }))
            }))
        });
        let chips = h_flex().gap_1().flex_wrap().children(ROW_FILTERS.iter().zip(counts).map(|((f, id, label), n)| {
            let f = *f;
            let chip = Button::new(*id).small().label(format!("{label} ({n})"));
            let chip = if f == filter { chip.primary() } else { chip.ghost() };
            chip.on_click(cx.listener(move |this, _, _, cx| {
                this.table.update(cx, |t, cx| {
                    t.delegate_mut().set_filter(f);
                    cx.notify();
                });
            }))
        }));
        let selection_button = |id: &'static str, label: &'static str, direction: Direction| {
            Button::new(id)
                .small()
                .label(label)
                .disabled(locked || selected == 0)
                .on_click(cx.listener(move |this, _, _, cx| this.redirect_selection(direction, cx)))
        };
        let selection = h_flex()
            .gap_2()
            .items_center()
            .child(ui::text("plan-selection", crate::format::items(selected) + " selected").text_sm().text_color(muted))
            .child(selection_button("sel-left", "← To the left", Direction::Left))
            .child(selection_button("sel-none", "Leave alone", Direction::None))
            .child(selection_button("sel-right", "To the right →", Direction::Right))
            .child(div().text_xs().text_color(muted).child(
                "Select rows with a click or the arrow keys; hold Ctrl or Shift and click for more. L, N and R change the selected rows; the arrows in a row change that row only.",
            ));

        v_flex()
            .gap_2()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(border)
            .child(ui::text("plan-sides", sides).text_sm().text_color(muted))
            .when_some(pair_chips, |this, chips| this.child(chips))
            .child(ui::text("plan-totals", totals).text_sm().font_medium())
            .children(warnings.into_iter().enumerate().map(|(n, w)| {
                ui::text(SharedString::from(format!("plan-warning-{n}")), format!("Warning: {w}"))
                    .text_sm()
                    .text_color(warning)
            }))
            .child(chips)
            .child(selection)
            .when_some(problem, |this, p| {
                this.child(ui::text("plan-problem", format!("Not changed: {p}")).text_sm().text_color(warning))
            })
            .into_any_element()
    }
}

impl Render for Preview {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let phase = self.phase;
        // The buttons and the table come and go with the phase. Put the keyboard
        // on the plan when it appears, otherwise on the preview itself.
        if std::mem::take(&mut self.refocus) && !window.has_active_dialog(cx) {
            if phase == Phase::Ready {
                self.table.update(cx, |t, cx| gpui_kit::Focusable::focus_handle(t, cx).focus(window, cx));
            } else {
                self.focus.focus(window, cx);
            }
        }
        let theme = cx.theme();
        let (muted, danger, success, border) = (theme.muted_foreground, theme.danger, theme.success, theme.border);
        let title = format!("{} — {}", self.job.name, self.job.mode.label());
        let cancelling = self.cancel.as_ref().is_some_and(|c| c.is_cancelled());

        let header = h_flex()
            .gap_2()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(border)
            .child(
                Button::new("sync-back")
                    .small()
                    .label("Back to the jobs")
                    .disabled(phase == Phase::Running)
                    .on_click(cx.listener(|this, _, _, cx| this.close(cx))),
            )
            .child(ui::text("preview-title", title).font_semibold().flex_1().min_w_0().truncate())
            .when(phase != Phase::Comparing && phase != Phase::Running, |this| {
                this.child(
                    Button::new("sync-recompare")
                        .small()
                        .label("Compare again")
                        .on_click(cx.listener(|this, _, _, cx| this.compare(cx))),
                )
            })
            .when(phase == Phase::Ready, |this| {
                this.child(
                    Button::new("sync-synchronize")
                        .small()
                        .primary()
                        .label("Synchronize")
                        .on_click(cx.listener(|this, _, window, cx| this.synchronize(false, window, cx))),
                )
            });

        // UI-17: the outcome has a sign as well as a colour.
        let message = self.message.clone().map(|(ok, text)| {
            h_flex()
                .gap_2()
                .px_3()
                .py_2()
                .text_sm()
                .text_color(if ok { success } else { danger })
                .child(Icon::new(if ok { IconName::CircleCheck } else { IconName::TriangleAlert }).small())
                .child(ui::text("preview-message", text))
        });

        let body = match phase {
            Phase::Comparing => v_flex()
                .flex_1()
                .items_center()
                .justify_center()
                .gap_3()
                .child(Spinner::new())
                .child(ui::text("compare-progress", progress_text(self.progress.as_ref())).text_sm())
                .child(
                    Button::new("compare-cancel")
                        .label(if cancelling { "Stopping…" } else { "Cancel" })
                        .disabled(cancelling)
                        .on_click(cx.listener(|this, _, _, cx| this.cancel_compare(cx))),
                )
                .into_any_element(),
            Phase::Failed => v_flex()
                .flex_1()
                .p_3()
                .child(div().text_sm().text_color(muted).child("No preview could be made. Nothing was changed."))
                .into_any_element(),
            Phase::Ready => v_flex()
                .flex_1()
                .min_h_0()
                .child(self.render_plan(cx))
                .child(
                    div().id("plan-table").flex_1().min_h_0().child(
                        DataTable::new(&self.table)
                            .stripe(false)
                            .bordered(false)
                            .accessibility_label("What synchronizing will do, one row per file or folder"),
                    ),
                )
                .into_any_element(),
            Phase::Running => v_flex()
                .flex_1()
                .items_center()
                .justify_center()
                .gap_3()
                .child(Spinner::new())
                .child(
                    ui::text("sync-running", "Synchronizing… You can follow, pause or cancel it on the Queue page.")
                        .text_sm(),
                )
                .into_any_element(),
            Phase::Done => {
                let mut lines = vec![];
                for report in &self.reports {
                    lines.extend(report_lines(report));
                }
                div()
                    .flex_1()
                    .min_h_0()
                    .child(
                        v_flex()
                            .id("sync-report")
                            .size_full()
                            .p_3()
                            .gap_1()
                            .children(lines.into_iter().enumerate().map(|(n, line)| {
                                ui::text(SharedString::from(format!("report-line-{n}")), line).text_sm()
                            }))
                            .child(
                                div()
                                    .pt_2()
                                    .text_sm()
                                    .text_color(muted)
                                    .child("This preview is used up. Compare again to see what is left to do."),
                            )
                            .overflow_y_scrollbar(),
                    )
                    .into_any_element()
            }
        };

        v_flex()
            .id("sync-preview")
            .track_focus(&self.focus)
            .key_context(keys::PLAN)
            .on_action(cx.listener(|this, _: &keys::PlanToLeft, _, cx| this.redirect_selection(Direction::Left, cx)))
            .on_action(cx.listener(|this, _: &keys::PlanToRight, _, cx| this.redirect_selection(Direction::Right, cx)))
            .on_action(
                cx.listener(|this, _: &keys::PlanLeaveAlone, _, cx| this.redirect_selection(Direction::None, cx)),
            )
            .on_action(cx.listener(|this, _: &keys::PlanSynchronize, window, cx| {
                if this.phase == Phase::Ready {
                    this.synchronize(false, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &keys::PlanBack, _, cx| {
                if this.phase != Phase::Running {
                    this.close(cx);
                }
            }))
            .size_full()
            .min_h_0()
            .child(header)
            .when_some(message, |this, m| this.child(m))
            .child(body)
    }
}
