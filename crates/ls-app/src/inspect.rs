//! Looking closely at the queue: the order of the jobs, the detail view of
//! one transfer, speed limits while transfers run, and the groups of the
//! Downloads list (UI-7, UI-8, UI-11).

use crate::bridge::Shared;
use crate::format::{human, human_rate, kind_label, limit_field, limit_text, parse_limit};
use crate::keys::{self, DialogCancel};
use crate::queue::{QueueModel, SharedQueue, job_title};
use crate::ui;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::DialogId;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, StyledExt as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::{
    App, AppContext as _, Context, Entity, FocusHandle, InteractiveElement as _, IntoElement, ParentElement as _,
    Render, SharedString, Styled as _, Subscription, Window, div, px,
};
use ls_engine::{Dest, ItemState, ItemView, JobId, JobKind, JobState, JobView};
use ls_xfer::{Phase, Progress, Strategy};
use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

type DialogSlot = Rc<Cell<Option<DialogId>>>;

fn close(slot: &DialogSlot, window: &mut Window, cx: &mut App) {
    if let Some(id) = slot.get() {
        window.close_dialog_by_id(id, cx);
    }
}

// ---------------------------------------------------------------------------
// Order of the queue (UI-7)
// ---------------------------------------------------------------------------

/// Where a job goes when it is moved one place up or down among the jobs
/// that can still be moved. `movable` are those jobs in the order of the
/// queue. The answer is what `Command::Reorder` wants: the job to stand
/// before, or `None` for the end. No answer when the job is already there.
pub fn reorder_target(movable: &[JobId], id: JobId, up: bool) -> Option<Option<JobId>> {
    let at = movable.iter().position(|j| *j == id)?;
    if up {
        (at > 0).then(|| Some(movable[at - 1]))
    } else {
        (at + 1 < movable.len()).then(|| movable.get(at + 2).copied())
    }
}

// ---------------------------------------------------------------------------
// Words for what the engine reports (UI-8)
// ---------------------------------------------------------------------------

pub fn strategy_label(strategy: Strategy) -> &'static str {
    match strategy {
        Strategy::ServerCopy => "copied by the storage itself, no data through this computer",
        Strategy::Segmented => "several connections, each fetching its own part of the file",
        Strategy::MultipartParts => "upload in parts, several at a time",
        Strategy::SingleStream => "one connection",
    }
}

fn phase_label(phase: Phase) -> &'static str {
    match phase {
        Phase::Transferring => "transferring",
        Phase::Verifying => "checking the copy",
        Phase::Finishing => "finishing",
    }
}

fn item_state_label(state: ItemState) -> &'static str {
    match state {
        ItemState::Queued => "waiting",
        ItemState::Running => "running",
        ItemState::Paused => "paused",
        ItemState::Done => "done",
        ItemState::Failed => "failed",
        ItemState::Skipped => "skipped",
        ItemState::Cancelled => "cancelled",
        ItemState::LinkExpired => "waiting for a new link",
    }
}

/// How many characters the segment map has.
const MAP_CELLS: u64 = 40;

/// The file as a row of characters: `#` is done, `>` is being transferred
/// now, `.` is still waiting. The engine reports the parts that remain.
pub fn segment_map(progress: &Progress) -> String {
    if progress.size == 0 {
        return String::new();
    }
    (0..MAP_CELLS)
        .map(|cell| {
            let from = progress.size * cell / MAP_CELLS;
            let to = (progress.size * (cell + 1) / MAP_CELLS).max(from + 1);
            let mut mark = '#';
            for s in &progress.segments {
                if s.range.start < to && s.range.end > from {
                    if s.active {
                        mark = '>';
                        break;
                    }
                    mark = '.';
                }
            }
            mark
        })
        .collect()
}

/// One line per part that is being transferred now, with its speed.
pub fn connection_lines(progress: &Progress) -> Vec<String> {
    progress
        .segments
        .iter()
        .filter(|s| s.active)
        .enumerate()
        .map(|(n, s)| {
            format!(
                "Connection {}: {} left of the part from {} to {}, {}",
                n + 1,
                human(s.range.end.saturating_sub(s.range.start)),
                human(s.range.start),
                human(s.range.end),
                human_rate(s.rate_bps)
            )
        })
        .collect()
}

/// What is known about a transfer that is running now.
pub fn live_lines(progress: &Progress) -> Vec<String> {
    let waiting = progress.segments.iter().filter(|s| !s.active).count();
    let mut lines = vec![format!(
        "Transport: {}. {} now, {}, {}.",
        strategy_label(progress.strategy),
        match progress.connections {
            1 => "1 connection".to_string(),
            n => format!("{n} connections"),
        },
        human_rate(progress.rate_bps),
        phase_label(progress.phase)
    )];
    if !progress.why.is_empty() {
        lines.push(format!("Why: {}", progress.why));
    }
    if !progress.segments.is_empty() {
        lines.push(format!(
            "Map: {}  (# done, > in progress, . waiting; {waiting} parts waiting)",
            segment_map(progress)
        ));
        lines.extend(connection_lines(progress));
    }
    lines
}

/// What is known about a file of a job, in lines of text.
pub fn item_lines(item: &ItemView, live: Option<&Progress>) -> Vec<String> {
    let done = live.map_or(item.bytes_done, |p| p.bytes_done.max(item.bytes_done));
    let size = live.map_or(item.size, |p| p.size.max(item.size));
    let amount = if size > 0 {
        format!(", {} of {} ({:.0}%)", human(done.min(size)), human(size), done.min(size) as f64 * 100.0 / size as f64)
    } else {
        String::new()
    };
    let mut lines = vec![format!("{}: {}{amount}", item.display_name(), item_state_label(item.state))];
    if let Some(p) = live.filter(|_| item.state == ItemState::Running) {
        lines.extend(live_lines(p));
    }
    if let Some(step) = item.move_step {
        lines.push(format!("Move step reached: {}", format!("{step:?}").to_lowercase()));
    }
    if let Some(o) = &item.outcome {
        let transport = o.strategy.map(strategy_label).unwrap_or("not recorded");
        lines.push(format!("Transport used: {transport}."));
        if !o.why.is_empty() {
            lines.push(format!("Why: {}", o.why));
        }
        lines.push(match o.verified {
            Some(level) => format!("Checked after the transfer: {}.", level.label()),
            None => "Checked after the transfer: no check was made.".to_string(),
        });
        lines.push(format!(
            "Took {:.1} s with at most {}.",
            o.seconds,
            if o.connections_peak == 1 {
                "1 connection".to_string()
            } else {
                format!("{} connections", o.connections_peak)
            }
        ));
    }
    if let Some(error) = item.error.as_deref().filter(|e| !e.is_empty()) {
        lines.push(format!("Failed because: {error}"));
    }
    lines
}

const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

/// The speed samples as a row of bars, oldest first, and the same in words.
pub fn speed_history(samples: &[f64]) -> (String, String) {
    if samples.is_empty() {
        return (String::new(), "No speed has been measured for this job in this session yet.".into());
    }
    let top = samples.iter().cloned().fold(0.0, f64::max);
    let low = samples.iter().cloned().fold(f64::INFINITY, f64::min);
    let bars = samples
        .iter()
        .map(|s| if top <= 0.0 { BARS[0] } else { BARS[((s / top) * 7.0).round().clamp(0.0, 7.0) as usize] })
        .collect();
    let words = format!(
        "Speed over the last {} measurements (about one a second): lowest {}, highest {}, latest {}.",
        samples.len(),
        human_rate(low),
        human_rate(top),
        human_rate(*samples.last().unwrap_or(&0.0))
    );
    (bars, words)
}

/// What the top of the detail view says about the whole job.
pub fn job_lines(job: &JobView, global_down: u64, global_up: u64) -> Vec<String> {
    let mut lines = vec![
        format!("{}, {}", kind_label(job.kind), crate::queue::job_state_text(job).to_lowercase()),
        crate::format::progress_line(job),
        format!(
            "Speed limit of this job: {}. Limits for everything: download {}, upload {}.",
            limit_text(job.spec.options.limit_bps),
            limit_text(global_down),
            limit_text(global_up)
        ),
    ];
    if let Some(method) = job.move_method {
        lines.push(format!("Move method: {}", method.describe()));
    }
    lines
}

// ---------------------------------------------------------------------------
// The detail view (UI-8)
// ---------------------------------------------------------------------------

/// How many files the detail view lists.
const ITEMS_SHOWN: u64 = 100;

pub struct Inspector {
    job: JobId,
    queue: Entity<QueueModel>,
    items: Vec<ItemView>,
    failed: Vec<ItemView>,
    loading: bool,
    loaded_at: Option<Instant>,
    close_focus: FocusHandle,
    dialog: DialogSlot,
    _subscriptions: Vec<Subscription>,
}

impl Inspector {
    fn reload(&mut self, cx: &mut Context<Self>) {
        // The engine tells about progress ten times a second; the list of files is read less often.
        if self.loading || self.loaded_at.is_some_and(|at| at.elapsed() < Duration::from_millis(700)) {
            return;
        }
        self.loading = true;
        let core = crate::bridge::Core::get(cx).clone();
        let session = core.session.clone();
        let job = self.job;
        let load =
            core.spawn(async move { (session.items(job, 0, ITEMS_SHOWN).await, session.failed_items(job, 50).await) });
        cx.spawn(async move |this, cx| {
            let loaded = load.await;
            let _ = this.update(cx, |this, cx| {
                this.loading = false;
                this.loaded_at = Some(Instant::now());
                if let Ok((items, failed)) = loaded {
                    this.items = items.unwrap_or_default();
                    this.failed = failed.unwrap_or_default();
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Everything the view says, in order (tests read it).
    pub fn lines(&self, cx: &App) -> Vec<String> {
        let queue = self.queue.read(cx);
        let settings = &Shared::get(cx).read(cx).settings.transfers;
        let Some(job) = queue.state.job(self.job) else {
            return vec!["This job is no longer in the queue.".into()];
        };
        let mut lines = job_lines(job, settings.limit_down_bps, settings.limit_up_bps);
        let (bars, words) = speed_history(&queue.speed_samples(self.job));
        if !bars.is_empty() {
            lines.push(bars);
        }
        lines.push(words);
        // Files that are being transferred now come first.
        let mut items: Vec<&ItemView> = self.items.iter().collect();
        items.sort_by_key(|i| (i.state != ItemState::Running, i.id));
        lines.push(format!("Files ({} of {} listed):", items.len(), job.total_items.max(items.len() as u64)));
        for item in items {
            lines.extend(item_lines(item, queue.live_progress(self.job, item.id)));
        }
        if !self.failed.is_empty() {
            lines.push(format!("Failed ({}):", job.failed_items.max(self.failed.len() as u64)));
            for item in &self.failed {
                lines.push(format!(
                    "{}: {}",
                    item.display_name(),
                    item.error.clone().unwrap_or_else(|| "no reason was recorded".into())
                ));
            }
        }
        lines
    }
}

impl Render for Inspector {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let lines = self.lines(cx);
        let theme = cx.theme();
        let (muted, border) = (theme.muted_foreground, theme.border);
        let rows = lines.into_iter().enumerate().map(|(n, line)| {
            // Headings end with a colon; facts about a file are set in.
            let heading = line.ends_with(':');
            let fact = ["Transport", "Map:", "Connection ", "Why:", "Checked ", "Took ", "Failed because", "Move step"]
                .iter()
                .any(|p| line.starts_with(p));
            let row = ui::text(SharedString::from(format!("inspect-line-{n}")), line).text_sm().min_h(px(18.));
            if heading {
                row.font_medium().pt_2()
            } else if fact {
                row.pl_4().text_xs().text_color(muted)
            } else {
                row
            }
        });
        v_flex()
            .key_context(keys::DIALOG)
            .on_action(cx.listener(|this, _: &DialogCancel, window, cx| close(&this.dialog, window, cx)))
            .gap_3()
            .child(div().h(px(420.)).border_1().border_color(border).p_2().child(
                v_flex().id("inspect-lines").size_full().font_family("monospace").children(rows).overflow_y_scrollbar(),
            ))
            .child(
                h_flex().justify_end().child(
                    Button::new("inspect-close")
                        .primary()
                        .label("Close")
                        .track_focus(&self.close_focus)
                        .on_click(cx.listener(|this, _, window, cx| close(&this.dialog, window, cx))),
                ),
            )
    }
}

/// UI-8: the detail view of one job. It follows the job while it is open.
pub fn open_inspector(job: &JobView, window: &mut Window, cx: &mut App) -> Entity<Inspector> {
    let dialog: DialogSlot = Rc::new(Cell::new(None));
    let title = SharedString::from(format!("Transfer details of “{}”", job_title(job)));
    let close_focus = cx.focus_handle();
    let id = job.id;
    let body = cx.new(|cx| {
        let queue = SharedQueue::get(cx);
        let follow = cx.observe(&queue, |this: &mut Inspector, _, cx| {
            this.reload(cx);
            cx.notify();
        });
        let mut this = Inspector {
            job: id,
            queue,
            items: vec![],
            failed: vec![],
            loading: false,
            loaded_at: None,
            close_focus: close_focus.clone(),
            dialog: dialog.clone(),
            _subscriptions: vec![follow],
        };
        this.reload(cx);
        this
    });
    let first = Cell::new(true);
    let shown = body.clone();
    let opened = window.open_dialog(cx, move |d, window, cx| {
        if first.replace(false) {
            close_focus.focus(window, cx);
        }
        d.title(title.clone())
            .w(px(760.))
            .overlay_closable(true)
            .keyboard(false)
            .close_button(false)
            .child(shown.clone())
    });
    dialog.set(Some(opened));
    body
}

// ---------------------------------------------------------------------------
// Limits while transfers run (UI-7)
// ---------------------------------------------------------------------------

/// Ask for the speed limit of one job and tell the engine at once.
pub fn open_job_limit(job: &JobView, window: &mut Window, cx: &mut App) {
    let id = job.id;
    crate::dialogs::open_text_prompt(
        crate::dialogs::TextPrompt::new(format!("Speed limit of “{}”", job_title(job)), "Set limit")
            .description(
                "The most this job may use, for example 500k or 20M (bytes a second). Leave it empty for no limit of its own. It applies at once, also while the job runs; the limits for everything still apply as well.",
            )
            .placeholder("No limit")
            .initial(limit_field(job.spec.options.limit_bps)),
        window,
        cx,
        move |typed, _, cx| {
            let bps = parse_limit(&typed)?;
            SharedQueue::get(cx).update(cx, |q, cx| q.set_job_limit(id, bps, cx));
            Ok(())
        },
        |_, _| {},
    );
}

struct LimitsBody {
    down: Entity<InputState>,
    up: Entity<InputState>,
    error: Option<SharedString>,
    dialog: DialogSlot,
    _subscriptions: Vec<Subscription>,
}

impl LimitsBody {
    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let parsed =
            parse_limit(&self.down.read(cx).value()).map_err(|e| format!("Download limit: {e}")).and_then(|down| {
                Ok((down, parse_limit(&self.up.read(cx).value()).map_err(|e| format!("Upload limit: {e}"))?))
            });
        let saved = parsed.and_then(|(down, up)| {
            Shared::get(cx).update(cx, |s, cx| {
                s.update_settings(cx, |s| {
                    s.transfers.limit_down_bps = down;
                    s.transfers.limit_up_bps = up;
                })
                .map_err(|e| format!("The limits could not be saved: {e}. Nothing was changed."))
            })
        });
        match saved {
            Ok(()) => close(&self.dialog, window, cx),
            Err(e) => {
                self.error = Some(e.into());
                cx.notify();
            }
        }
    }
}

impl Render for LimitsBody {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let danger = cx.theme().danger;
        let field = |label: &'static str, input: Input| {
            h_flex()
                .gap_2()
                .child(div().w(px(130.)).flex_shrink_0().text_sm().child(label))
                .child(div().flex_1().child(input))
        };
        v_flex()
            .key_context(keys::DIALOG)
            .on_action(cx.listener(|this, _: &DialogCancel, window, cx| close(&this.dialog, window, cx)))
            .gap_3()
            .child(
                ui::text(
                    "limits-help",
                    "The most all transfers together may use, for example 500k or 20M (bytes a second). Empty means no limit. The change applies at once to transfers that are running, and is saved in the settings.",
                )
                .text_sm(),
            )
            .child(field("Download limit", Input::new(&self.down).id("limits-down").aria_label("Download limit for everything").small()))
            .child(field("Upload limit", Input::new(&self.up).id("limits-up").aria_label("Upload limit for everything").small()))
            .children(self.error.clone().map(|e| ui::outcome("limits-error", false, e).text_sm().text_color(danger)))
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("limits-cancel")
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, window, cx| close(&this.dialog, window, cx))),
                    )
                    .child(
                        Button::new("limits-ok")
                            .primary()
                            .label("Apply")
                            .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
                    ),
            )
    }
}

/// UI-7: the limits for all transfers, changed without leaving the queue.
pub fn open_global_limits(window: &mut Window, cx: &mut App) {
    let dialog: DialogSlot = Rc::new(Cell::new(None));
    let transfers = Shared::get(cx).read(cx).settings.transfers.clone();
    let body = cx.new(|cx| {
        let down = cx.new(|cx| {
            InputState::new(window, cx).placeholder("No limit").default_value(limit_field(transfers.limit_down_bps))
        });
        let up = cx.new(|cx| {
            InputState::new(window, cx).placeholder("No limit").default_value(limit_field(transfers.limit_up_bps))
        });
        let subscriptions = [&down, &up]
            .map(|field| {
                cx.subscribe_in(field, window, |this: &mut LimitsBody, _, event: &InputEvent, window, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.submit(window, cx);
                    }
                })
            })
            .into_iter()
            .collect();
        LimitsBody { down, up, error: None, dialog: dialog.clone(), _subscriptions: subscriptions }
    });
    let down = body.read(cx).down.clone();
    let first = Cell::new(true);
    let id = window.open_dialog(cx, move |d, window, cx| {
        if first.replace(false) {
            down.update(cx, |state, cx| state.focus(window, cx));
        }
        d.title("Speed limits for everything")
            .w(px(520.))
            .overlay_closable(false)
            .keyboard(false)
            .close_button(false)
            .child(body.clone())
    });
    dialog.set(Some(id));
}

// ---------------------------------------------------------------------------
// Groups of the Downloads list (UI-11)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Grouping {
    #[default]
    None,
    /// By the categories of the settings (Video, Music, …), which also decide the folder.
    Category,
    State,
}

impl Grouping {
    pub fn label(self) -> &'static str {
        match self {
            Grouping::None => "One list",
            Grouping::Category => "By type",
            Grouping::State => "By status",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Grouping::None => Grouping::Category,
            Grouping::Category => Grouping::State,
            Grouping::State => Grouping::None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Group {
    /// Stable between draws, for remembering what is folded away.
    pub key: String,
    pub title: String,
    pub jobs: Vec<JobView>,
}

impl Group {
    /// What the heading of the group says.
    pub fn heading(&self) -> String {
        format!("{} ({})", self.title, self.jobs.len())
    }
}

/// The name of the file a download saves, as far as it is known.
pub fn download_name(job: &JobView) -> String {
    if let Some(Dest::Exact(to)) = &job.spec.dest {
        return to.name().to_string();
    }
    let Some(url) = &job.spec.url else { return job.label.clone() };
    if let Some(name) = url.file_name.as_deref().filter(|n| !n.is_empty()) {
        return name.to_string();
    }
    let path = url.url.split(['?', '#']).next().unwrap_or_default();
    path.rsplit('/').next().unwrap_or_default().to_string()
}

fn state_group(state: JobState) -> (&'static str, &'static str) {
    match state {
        JobState::Running | JobState::Scanning => ("running", "In progress"),
        JobState::NeedsAttention => ("attention", "Waiting for you"),
        JobState::Queued | JobState::Paused => ("waiting", "Waiting or paused"),
        JobState::Failed | JobState::PartlyFailed => ("failed", "Failed"),
        JobState::Done => ("done", "Finished"),
        JobState::Cancelled => ("cancelled", "Cancelled"),
    }
}

const STATE_ORDER: [&str; 6] = ["running", "attention", "waiting", "failed", "done", "cancelled"];

/// The jobs in groups, each keeping the order the jobs came in. Groups
/// without jobs are left out. `category` names the category of a file name.
pub fn group_jobs(
    jobs: Vec<JobView>,
    by: Grouping,
    categories: &[String],
    category: impl Fn(&str) -> Option<String>,
) -> Vec<Group> {
    let mut groups: Vec<Group> = match by {
        Grouping::None => return vec![Group { key: "all".into(), title: "All".into(), jobs }],
        Grouping::Category => categories
            .iter()
            .map(|name| Group { key: format!("type-{}", name.to_lowercase()), title: name.clone(), jobs: vec![] })
            .chain([Group { key: "type-".into(), title: "Other".into(), jobs: vec![] }])
            .collect(),
        Grouping::State => STATE_ORDER
            .iter()
            .map(|key| Group { key: format!("state-{key}"), title: String::new(), jobs: vec![] })
            .collect(),
    };
    for job in jobs {
        let key = match by {
            Grouping::Category if job.kind == JobKind::Download => {
                format!("type-{}", category(&download_name(&job)).unwrap_or_default().to_lowercase())
            }
            Grouping::Category => "type-".to_string(),
            _ => {
                let (key, title) = state_group(job.state);
                if let Some(g) = groups.iter_mut().find(|g| g.key == format!("state-{key}")) {
                    g.title = title.to_string();
                }
                format!("state-{key}")
            }
        };
        match groups.iter_mut().find(|g| g.key == key) {
            Some(group) => group.jobs.push(job),
            // A category that is not in the list any more.
            None => groups.last_mut().expect("there is always a last group").jobs.push(job),
        }
    }
    groups.retain(|g| !g.jobs.is_empty());
    groups
}

#[cfg(test)]
mod tests {
    use super::*;
    use ls_engine::{JobSpec, Location, UrlSource};
    use ls_vfs::VPath;
    use ls_xfer::SegmentView;

    #[test]
    fn a_job_moves_one_place_among_the_jobs_that_can_move() {
        let queue = [4, 7, 9];
        assert_eq!(reorder_target(&queue, 7, true), Some(Some(4)));
        assert_eq!(reorder_target(&queue, 4, true), None, "already first");
        assert_eq!(reorder_target(&queue, 4, false), Some(Some(9)), "down one: before the one after the next");
        assert_eq!(reorder_target(&queue, 7, false), Some(None), "to the end");
        assert_eq!(reorder_target(&queue, 9, false), None, "already last");
        assert_eq!(reorder_target(&queue, 1, true), None, "not a job that can move");
    }

    fn progress() -> Progress {
        Progress {
            bytes_done: 50 << 20,
            size: 100 << 20,
            rate_bps: 3.0 * 1048576.0,
            connections: 2,
            strategy: Strategy::Segmented,
            why: "Large file.".into(),
            segments: vec![
                SegmentView { range: (25 << 20)..(50 << 20), active: true, rate_bps: 2.0 * 1048576.0 },
                SegmentView { range: (75 << 20)..(100 << 20), active: false, rate_bps: 0.0 },
            ],
            phase: Phase::Transferring,
        }
    }

    #[test]
    fn the_segment_map_and_the_connections_are_text() {
        let p = progress();
        let map = segment_map(&p);
        assert_eq!(map, format!("{}{}{}{}", "#".repeat(10), ">".repeat(10), "#".repeat(10), ".".repeat(10)));
        assert_eq!(
            connection_lines(&p),
            ["Connection 1: 25.0 MiB left of the part from 25.0 MiB to 50.0 MiB, 2.0 MiB/s"]
        );
        let lines = live_lines(&p);
        assert_eq!(
            lines[0],
            "Transport: several connections, each fetching its own part of the file. 2 connections now, 3.0 MiB/s, transferring."
        );
        assert_eq!(lines[1], "Why: Large file.");
        assert!(lines[2].starts_with("Map: ##########>") && lines[2].contains("1 parts waiting"), "{}", lines[2]);
        assert_eq!(segment_map(&Progress { size: 0, ..p }), "");
    }

    fn item(state: ItemState) -> ItemView {
        ItemView {
            id: 3,
            job_id: 1,
            op: ls_engine::Op::Transfer,
            phase: 0,
            src: None,
            dst: Some(Location::local(VPath::parse("C:/out/reel.mov").unwrap())),
            size: 100 << 20,
            state,
            bytes_done: 10 << 20,
            error: None,
            outcome: None,
            move_step: None,
        }
    }

    #[test]
    fn a_file_says_its_progress_its_transport_and_what_was_checked() {
        let running = item_lines(&item(ItemState::Running), Some(&progress()));
        assert_eq!(running[0], "reel.mov: running, 50.0 MiB of 100.0 MiB (50%)");
        assert!(running[1].starts_with("Transport: several connections"));

        let mut done = item(ItemState::Done);
        done.bytes_done = done.size;
        done.outcome = Some(ls_engine::ItemOutcome {
            strategy: Some(Strategy::SingleStream),
            why: "Server ignored the range request; using one connection".into(),
            verified: Some(ls_xfer::VerifyLevel::Checksum),
            seconds: 12.34,
            connections_peak: 1,
        });
        assert_eq!(
            item_lines(&done, None),
            [
                "reel.mov: done, 100.0 MiB of 100.0 MiB (100%)",
                "Transport used: one connection.",
                "Why: Server ignored the range request; using one connection",
                "Checked after the transfer: checksum.",
                "Took 12.3 s with at most 1 connection.",
            ]
        );
        let mut failed = item(ItemState::Failed);
        failed.error = Some("the disk is full".into());
        assert_eq!(item_lines(&failed, None).last().unwrap(), "Failed because: the disk is full");
        let mut unchecked = done.clone();
        unchecked.outcome.as_mut().unwrap().verified = None;
        assert!(item_lines(&unchecked, None).contains(&"Checked after the transfer: no check was made.".to_string()));
    }

    #[test]
    fn the_speed_history_is_bars_and_words() {
        let (bars, words) = speed_history(&[0.0, 524288.0, 1048576.0]);
        assert_eq!(bars, "▁▅█");
        assert_eq!(
            words,
            "Speed over the last 3 measurements (about one a second): lowest 0 bytes/s, highest 1.0 MiB/s, latest 1.0 MiB/s."
        );
        assert_eq!(speed_history(&[]).0, "");
        assert_eq!(speed_history(&[0.0, 0.0]).0, "▁▁");
    }

    fn download(id: JobId, url: &str, state: JobState) -> JobView {
        let spec = JobSpec::download(
            UrlSource { url: url.into(), ..Default::default() },
            Location::local(VPath::parse("C:/dl").unwrap()),
        );
        JobView {
            rolling_back: false,
            link_expired: false,
            queue_position: None,
            id,
            kind: JobKind::Download,
            label: String::new(),
            state,
            created_ms: 0,
            finished_ms: None,
            error: None,
            total_items: 1,
            done_items: 0,
            failed_items: 0,
            skipped_items: 0,
            total_bytes: 0,
            done_bytes: 0,
            scan_done: true,
            move_method: None,
            rate_bps: 0.0,
            spec,
        }
    }

    #[test]
    fn downloads_are_grouped_by_type_and_by_state_with_counts() {
        let jobs = vec![
            download(1, "https://example.test/a/film.MKV?token=1", JobState::Running),
            download(2, "https://example.test/song.mp3", JobState::Done),
            download(3, "https://example.test/clip.mkv#t=1", JobState::Done),
            download(4, "https://example.test/unknown", JobState::Failed),
        ];
        assert_eq!(download_name(&jobs[0]), "film.MKV");
        let categories = ["Video".to_string(), "Music".to_string(), "Documents".to_string()];
        let category = |name: &str| {
            let ext = name.rsplit_once('.')?.1.to_lowercase();
            match ext.as_str() {
                "mkv" => Some("Video".to_string()),
                "mp3" => Some("Music".to_string()),
                _ => None,
            }
        };
        let by_type = group_jobs(jobs.clone(), Grouping::Category, &categories, category);
        let headings: Vec<String> = by_type.iter().map(Group::heading).collect();
        assert_eq!(headings, ["Video (2)", "Music (1)", "Other (1)"], "empty groups are left out");
        assert_eq!(by_type[0].jobs.iter().map(|j| j.id).collect::<Vec<_>>(), [1, 3]);

        let by_state = group_jobs(jobs.clone(), Grouping::State, &categories, category);
        let headings: Vec<String> = by_state.iter().map(Group::heading).collect();
        assert_eq!(headings, ["In progress (1)", "Failed (1)", "Finished (2)"]);

        let one = group_jobs(jobs, Grouping::None, &categories, category);
        assert_eq!((one.len(), one[0].jobs.len()), (1, 4));
        assert_eq!(Grouping::None.next().next().next(), Grouping::None);
    }
}
