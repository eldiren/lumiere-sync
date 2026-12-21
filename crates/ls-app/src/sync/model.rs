//! The Sync page without any UI: wording, the job form, plan filters,
//! schedule decisions and the folder-change debounce.

use crate::files::model::{display_path, parse_typed_path};
use crate::format::{date, human, items};
use ls_engine::Location;
use ls_sync::{
    Automation, CompareBy, ConflictRule, DeletionPolicy, Direction, FilterSet, Filters, FolderPair, GuardLimits,
    GuardStop, Mode, Operation, Plan, PlanRow, Retention, SyncError, SyncJob, SyncReport, TimeOfDay, Totals, Trigger,
    Weekday,
};
use ls_vfs::VPath;

pub const WEEKDAYS: [(Weekday, &str); 7] = [
    (Weekday::Mon, "Mon"),
    (Weekday::Tue, "Tue"),
    (Weekday::Wed, "Wed"),
    (Weekday::Thu, "Thu"),
    (Weekday::Fri, "Fri"),
    (Weekday::Sat, "Sat"),
    (Weekday::Sun, "Sun"),
];

/// SYNC-1: one sentence on what a mode may delete.
pub fn mode_description(mode: &Mode) -> &'static str {
    match mode {
        Mode::TwoWay => {
            "Two-way: changes travel in both directions. A file you delete on one side is deleted on the other too."
        }
        Mode::Mirror => {
            "Mirror: the right folder becomes a copy of the left. Files that exist only on the right are deleted there."
        }
        Mode::Update => "Update: new and changed files are copied to the right. Nothing is ever deleted.",
        Mode::Custom(_) => "Custom: an action for each kind of difference, as set in the jobs file.",
    }
}

pub fn pairs_text(job: &SyncJob) -> String {
    let first = job.pairs.first().map(|p| format!("{}  ↔  {}", p.left, p.right)).unwrap_or_default();
    match job.pairs.len() {
        0 | 1 => first,
        n => format!("{first}  (and {} more)", n - 1),
    }
}

// ---------------------------------------------------------------------------
// Automation
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TriggerKind {
    #[default]
    Interval,
    Daily,
    Weekly,
    OnChange,
}

/// The automation part of the form. The form edits one trigger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutomationForm {
    pub enabled: bool,
    pub run_missed: bool,
    pub kind: TriggerKind,
    pub every: String,
    pub every_hours: bool,
    pub at: String,
    pub days: [bool; 7],
    pub settle_secs: String,
}

impl Default for AutomationForm {
    fn default() -> Self {
        Self {
            enabled: false,
            run_missed: true,
            kind: TriggerKind::Interval,
            every: "30".into(),
            every_hours: false,
            at: "02:00".into(),
            days: [true, true, true, true, true, false, false],
            settle_secs: "10".into(),
        }
    }
}

pub fn parse_time(s: &str) -> Result<TimeOfDay, String> {
    let bad = || format!("“{}” is not a time. Use hours and minutes, for example 02:30 or 18:00.", s.trim());
    let (h, m) = s.trim().split_once(':').ok_or_else(bad)?;
    let (h, m): (u8, u8) = (h.trim().parse().map_err(|_| bad())?, m.trim().parse().map_err(|_| bad())?);
    if h > 23 || m > 59 {
        return Err(bad());
    }
    Ok(TimeOfDay::new(h, m))
}

pub fn time_text(t: TimeOfDay) -> String {
    format!("{:02}:{:02}", t.hour, t.minute)
}

impl AutomationForm {
    pub fn from_automation(a: &Automation) -> Self {
        let mut f = Self { enabled: a.enabled, run_missed: a.run_missed, ..Default::default() };
        match a.triggers.first() {
            Some(Trigger::Interval { every_secs }) => {
                f.kind = TriggerKind::Interval;
                f.every_hours = *every_secs >= 3600 && every_secs.is_multiple_of(3600);
                f.every = (every_secs / if f.every_hours { 3600 } else { 60 }).max(1).to_string();
            }
            Some(Trigger::Daily { at }) => {
                f.kind = TriggerKind::Daily;
                f.at = time_text(*at);
            }
            Some(Trigger::Weekly { days, at }) => {
                f.kind = TriggerKind::Weekly;
                f.at = time_text(*at);
                f.days = WEEKDAYS.map(|(d, _)| days.contains(&d));
            }
            Some(Trigger::OnChange { settle_secs }) => {
                f.kind = TriggerKind::OnChange;
                f.settle_secs = settle_secs.to_string();
            }
            None => {}
        }
        f
    }

    fn trigger(&self) -> Result<Trigger, String> {
        Ok(match self.kind {
            TriggerKind::Interval => {
                let unit = if self.every_hours { "hours" } else { "minutes" };
                let n: u64 = match self.every.trim().parse() {
                    Ok(n) if (1..=10_000).contains(&n) => n,
                    _ => return Err(format!("“Every” needs a whole number of {unit}, 1 or more.")),
                };
                Trigger::Interval { every_secs: n * if self.every_hours { 3600 } else { 60 } }
            }
            TriggerKind::Daily => Trigger::Daily { at: parse_time(&self.at)? },
            TriggerKind::Weekly => {
                let days: Vec<Weekday> =
                    WEEKDAYS.iter().zip(self.days).filter(|(_, on)| *on).map(|(d, _)| d.0).collect();
                if days.is_empty() {
                    return Err("Choose at least one day of the week.".into());
                }
                Trigger::Weekly { days, at: parse_time(&self.at)? }
            }
            TriggerKind::OnChange => match self.settle_secs.trim().parse::<u64>() {
                Ok(n) if (1..=86_400).contains(&n) => Trigger::OnChange { settle_secs: n },
                _ => return Err("The quiet time before a run must be a number of seconds, 1 or more.".into()),
            },
        })
    }

    /// Build the automation, keeping any further triggers the job already had.
    pub fn build(&self, old: &Automation) -> Result<Automation, String> {
        if !self.enabled {
            // Keep what was configured so switching it back on restores it.
            return Ok(Automation { enabled: false, run_missed: self.run_missed, triggers: old.triggers.clone() });
        }
        let mut triggers = vec![self.trigger()?];
        triggers.extend(old.triggers.iter().skip(1).cloned());
        Ok(Automation { enabled: true, run_missed: self.run_missed, triggers })
    }
}

pub fn trigger_text(t: &Trigger) -> String {
    match t {
        Trigger::Interval { every_secs } if *every_secs >= 3600 && every_secs.is_multiple_of(3600) => {
            match every_secs / 3600 {
                1 => "every hour".into(),
                n => format!("every {n} hours"),
            }
        }
        Trigger::Interval { every_secs } => match (every_secs / 60).max(1) {
            1 => "every minute".into(),
            n => format!("every {n} minutes"),
        },
        Trigger::Daily { at } => format!("every day at {}", time_text(*at)),
        Trigger::Weekly { days, at } => {
            let names: Vec<&str> = WEEKDAYS.iter().filter(|(d, _)| days.contains(d)).map(|(_, n)| *n).collect();
            format!("on {} at {}", names.join(", "), time_text(*at))
        }
        Trigger::OnChange { settle_secs } => format!("when the folders change (after {settle_secs} s of quiet)"),
    }
}

/// Can this job be started by changes in its folders in this build? Only local folders are watched.
pub fn watchable(job: &SyncJob) -> bool {
    job.pairs.iter().any(|p| p.left.is_local() || p.right.is_local())
}

/// The "next run" column.
pub fn next_run_text(
    job: &SyncJob,
    now_ms: i64,
    last_run_ms: Option<i64>,
    utc_offset_secs: i32,
    running: bool,
) -> String {
    if running {
        return "Running now".into();
    }
    let a = &job.automation;
    if !a.enabled || a.triggers.is_empty() {
        return "Only when you start it".into();
    }
    let on_change = a.settle_secs().is_some();
    let timed = a.next_run(now_ms, last_run_ms, utc_offset_secs).map(|at| {
        if at <= now_ms + 1000 {
            "Next run: within a minute".to_string()
        } else {
            format!("Next run: {}", date(Some(at)))
        }
    });
    match (timed, on_change) {
        (Some(t), false) => t,
        (Some(t), true) if watchable(job) => format!("{t}, and when the folders change"),
        (Some(t), true) => format!("{t} (folder changes on a server are not watched in this build)"),
        (None, true) if watchable(job) => "No timer is set".into(),
        (None, _) => "Folder changes on a server are not watched in this build; add a timer".into(),
    }
}

/// SYNC-13: should a saved job be started by the timer right now?
///
/// `prev_ms` is when this was last asked. Looking from there catches a time of
/// day that passed between two checks, also for jobs that do not catch up on
/// missed runs.
pub fn is_due(
    job: &SyncJob,
    prev_ms: i64,
    now_ms: i64,
    last_run_ms: Option<i64>,
    utc_offset_secs: i32,
    busy: bool,
) -> bool {
    !busy && job.automation.next_run(prev_ms.min(now_ms), last_run_ms, utc_offset_secs).is_some_and(|at| at <= now_ms)
}

/// Folder-change trigger: remembers when something last changed and says when the quiet time is over.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChangeWatch {
    dirty_since_ms: Option<i64>,
    last_change_ms: i64,
    /// Changes before this time are our own writes settling.
    ignore_until_ms: i64,
}

/// How long after a run file events are still taken to be its own writes.
pub const OWN_WRITES_MS: i64 = 3000;

impl ChangeWatch {
    pub fn changed(&mut self, now_ms: i64, running: bool) {
        if running || now_ms < self.ignore_until_ms {
            return;
        }
        self.dirty_since_ms.get_or_insert(now_ms);
        self.last_change_ms = now_ms;
    }
    pub fn is_due(&self, now_ms: i64, settle_secs: u64) -> bool {
        self.dirty_since_ms.is_some() && now_ms - self.last_change_ms >= settle_secs as i64 * 1000
    }
    /// A run started: what was pending is being handled.
    pub fn started(&mut self) {
        self.dirty_since_ms = None;
    }
    pub fn finished(&mut self, now_ms: i64) {
        self.dirty_since_ms = None;
        self.ignore_until_ms = now_ms + OWN_WRITES_MS;
    }
}

// ---------------------------------------------------------------------------
// The job form
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DeletedChoice {
    #[default]
    RecycleBin,
    Versioning,
    Permanent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobForm {
    pub name: String,
    /// Typed folders: `(left, right)`.
    pub pairs: Vec<(String, String)>,
    pub mode: Mode,
    pub compare: CompareBy,
    pub include: String,
    pub exclude: String,
    pub min_size: String,
    pub max_size: String,
    pub deleted: DeletedChoice,
    pub versions_folder: String,
    pub keep_days: String,
    pub keep_min: String,
    pub keep_max: String,
    pub conflicts: ConflictRule,
    pub guard_percent: String,
    pub guard_count: String,
    pub guard_empty_root: bool,
    pub automation: AutomationForm,
}

impl Default for JobForm {
    fn default() -> Self {
        Self::from_job(&SyncJob { pairs: vec![], ..blank_job() })
    }
}

pub fn blank_job() -> SyncJob {
    let nowhere = Location::local(VPath::root());
    SyncJob { pairs: vec![], ..SyncJob::new("", nowhere.clone(), nowhere, Mode::TwoWay) }
}

fn opt_num<T: ToString>(v: Option<T>) -> String {
    v.map(|n| n.to_string()).unwrap_or_default()
}

/// Patterns as typed: separated by `;`, `|` or line breaks.
pub fn parse_patterns(s: &str) -> Vec<String> {
    s.split([';', '|', '\n']).map(str::trim).filter(|p| !p.is_empty()).map(String::from).collect()
}

fn parse_opt<T: std::str::FromStr>(s: &str, what: &str) -> Result<Option<T>, String> {
    match s.trim() {
        "" => Ok(None),
        t => t.parse().map(Some).map_err(|_| format!("{what} must be a whole number, or empty.")),
    }
}

fn parse_opt_size(s: &str, what: &str) -> Result<Option<u64>, String> {
    match s.trim() {
        "" => Ok(None),
        t => ls_config::parse_size(t).map(Some).ok_or_else(|| {
            format!("{what}: “{t}” is not a size. Use a number such as 500k, 20M or 2G, or leave it empty.")
        }),
    }
}

pub fn parse_folder(typed: &str, what: &str) -> Result<Location, String> {
    if typed.trim().is_empty() {
        return Err(format!("{what} is needed. Type a path such as D:\\Footage, or name:path for a saved remote."));
    }
    let loc = parse_typed_path(typed, &Location::local(VPath::root())).map_err(|e| format!("{what}: {e}"))?;
    if loc.is_local() && loc.path.is_root() && cfg!(windows) {
        return Err(format!("{what}: choose a drive or folder, not the whole computer."));
    }
    Ok(loc)
}

impl JobForm {
    pub fn from_job(job: &SyncJob) -> Self {
        let (deleted, versions_folder, keep) = match &job.deleted {
            DeletionPolicy::RecycleBin => (DeletedChoice::RecycleBin, String::new(), Retention::default()),
            DeletionPolicy::Permanent => (DeletedChoice::Permanent, String::new(), Retention::default()),
            DeletionPolicy::Versioning { folder, keep } => (DeletedChoice::Versioning, display_path(folder), *keep),
        };
        Self {
            name: job.name.clone(),
            pairs: job.pairs.iter().map(|p| (display_path(&p.left), display_path(&p.right))).collect(),
            mode: job.mode,
            compare: job.compare,
            include: job.filters.include.join("; "),
            exclude: job.filters.exclude.join("; "),
            min_size: opt_num(job.filters.min_size),
            max_size: opt_num(job.filters.max_size),
            deleted,
            versions_folder,
            keep_days: opt_num(keep.max_age_days),
            keep_min: opt_num(keep.min_count),
            keep_max: opt_num(keep.max_count),
            conflicts: job.conflicts,
            guard_percent: job.guard.max_delete_percent.to_string(),
            guard_count: job.guard.max_delete_count.to_string(),
            guard_empty_root: job.guard.stop_on_empty_root,
            automation: AutomationForm::from_automation(&job.automation),
        }
    }

    pub fn filters(&self, base: &Filters) -> Result<Filters, String> {
        Ok(Filters {
            include: parse_patterns(&self.include),
            exclude: parse_patterns(&self.exclude),
            min_size: parse_opt_size(&self.min_size, "Smallest file")?,
            max_size: parse_opt_size(&self.max_size, "Largest file")?,
            ..base.clone()
        })
    }

    /// Turn the form into a job. Settings the form does not show are kept from `base`.
    pub fn build(&self, base: &SyncJob) -> Result<SyncJob, String> {
        let name = self.name.trim().to_string();
        if name.is_empty() {
            return Err("Give the job a name.".into());
        }
        let mut pairs = vec![];
        for (n, (left, right)) in self.pairs.iter().enumerate() {
            if left.trim().is_empty() && right.trim().is_empty() && self.pairs.len() > 1 {
                continue;
            }
            let label = |side: &str| {
                if self.pairs.len() > 1 {
                    format!("The {side} folder of pair {}", n + 1)
                } else {
                    format!("The {side} folder")
                }
            };
            pairs.push(FolderPair::new(parse_folder(left, &label("left"))?, parse_folder(right, &label("right"))?));
        }
        if pairs.is_empty() {
            return Err("Add a pair of folders to keep in step.".into());
        }
        let deleted = match self.deleted {
            DeletedChoice::RecycleBin => DeletionPolicy::RecycleBin,
            DeletedChoice::Permanent => DeletionPolicy::Permanent,
            DeletedChoice::Versioning => DeletionPolicy::Versioning {
                folder: parse_folder(&self.versions_folder, "The versions folder")?,
                keep: Retention {
                    max_age_days: parse_opt(&self.keep_days, "“Remove versions older than”")?,
                    min_count: parse_opt(&self.keep_min, "“Always keep at least”")?,
                    max_count: parse_opt(&self.keep_max, "“Keep at most”")?,
                },
            },
        };
        let guard = GuardLimits {
            max_delete_percent: match self.guard_percent.trim().parse::<u8>() {
                Ok(p) if p <= 100 => p,
                _ => {
                    return Err("The deletion limit in percent must be a number from 0 to 100 (0 turns it off).".into());
                }
            },
            max_delete_count: self
                .guard_count
                .trim()
                .parse()
                .map_err(|_| "The deletion limit in files must be a whole number (0 turns it off).".to_string())?,
            stop_on_empty_root: self.guard_empty_root,
        };
        let job = SyncJob {
            name,
            pairs,
            mode: self.mode,
            compare: self.compare,
            filters: self.filters(&base.filters)?,
            deleted,
            conflicts: self.conflicts,
            guard,
            automation: self.automation.build(&base.automation)?,
            ..base.clone()
        };
        job.validate().map_err(|e| e.to_string())?;
        Ok(job)
    }
}

/// One listed item used to try filters on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SampleItem {
    pub rel: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime_ms: Option<i64>,
}

/// SYNC-12: how many of the sampled items the filters keep: `(kept, left out)`.
pub fn filter_counts(filters: &Filters, sample: &[SampleItem], now_ms: i64) -> Result<(usize, usize), String> {
    let set = FilterSet::compile(filters, now_ms).map_err(|e| e.to_string())?;
    let kept = sample.iter().filter(|i| set.matches(&i.rel, i.is_dir, i.size, i.mtime_ms)).count();
    Ok((kept, sample.len() - kept))
}

/// A name for a copy of a job that no other job has.
pub fn copy_name(name: &str, taken: impl Fn(&str) -> bool) -> String {
    let first = format!("{name} (copy)");
    if !taken(&first) {
        return first;
    }
    (2..).map(|n| format!("{name} (copy {n})")).find(|c| !taken(c)).unwrap_or(first)
}

// ---------------------------------------------------------------------------
// The preview
// ---------------------------------------------------------------------------

/// Which plan rows the preview shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RowFilter {
    #[default]
    All,
    ToRight,
    ToLeft,
    Deletions,
    Conflicts,
    Blocked,
    LeftAlone,
}

pub const ROW_FILTERS: [(RowFilter, &str, &str); 7] = [
    (RowFilter::All, "chip-all", "All"),
    (RowFilter::ToRight, "chip-to-right", "Copy to the right"),
    (RowFilter::ToLeft, "chip-to-left", "Copy to the left"),
    (RowFilter::Deletions, "chip-deletions", "Deletions"),
    (RowFilter::Conflicts, "chip-conflicts", "Conflicts"),
    (RowFilter::Blocked, "chip-blocked", "Cannot be handled"),
    (RowFilter::LeftAlone, "chip-left-alone", "Left alone"),
];

impl RowFilter {
    pub fn accepts(self, row: &PlanRow) -> bool {
        use Operation as O;
        match self {
            RowFilter::All => true,
            RowFilter::ToRight => matches!(row.op, O::CreateRight | O::UpdateRight | O::MoveRight),
            RowFilter::ToLeft => matches!(row.op, O::CreateLeft | O::UpdateLeft | O::MoveLeft),
            RowFilter::Deletions => matches!(row.op, O::DeleteLeft | O::DeleteRight),
            RowFilter::Conflicts => row.conflict,
            RowFilter::Blocked => row.is_blocked(),
            RowFilter::LeftAlone => row.op == O::Nothing && !row.is_blocked(),
        }
    }
}

pub fn visible_rows(plan: &Plan, filter: RowFilter) -> Vec<u32> {
    plan.rows().iter().enumerate().filter(|(_, r)| filter.accepts(r)).map(|(i, _)| i as u32).collect()
}

/// The arrow shown for a row: which way data (or a deletion) goes.
pub fn arrow(row: &PlanRow) -> &'static str {
    use Operation as O;
    match row.op {
        O::CreateRight | O::UpdateRight | O::MoveRight | O::DeleteRight => "→",
        O::CreateLeft | O::UpdateLeft | O::MoveLeft | O::DeleteLeft => "←",
        O::KeepBoth => "↔",
        O::Nothing | O::MovedAway => "–",
    }
}

pub fn what_differs(row: &PlanRow) -> String {
    match row.diff.blocked {
        Some(b) => b.message().to_string(),
        None if row.conflict => "Changed on both sides".into(),
        None => row.category().label().to_string(),
    }
}

pub fn action_text(row: &PlanRow) -> String {
    if row.is_unresolved_conflict() {
        return "–  Waiting for your choice".into();
    }
    format!("{}  {}", arrow(row), row.op.label())
}

pub fn size_text(size: Option<u64>) -> String {
    size.map(human).unwrap_or_default()
}

fn files(n: u64) -> String {
    if n == 1 { "1 file".into() } else { format!("{n} files") }
}

/// SYNC-6: the totals header, one entry per fact that is not zero.
pub fn totals_lines(t: &Totals, equal_files: u64) -> Vec<String> {
    let mut out = vec![];
    let mut line = |n: u64, text: String| {
        if n > 0 {
            out.push(text);
        }
    };
    let (to_right, to_left) = (t.create_right + t.update_right, t.create_left + t.update_left);
    line(to_right, format!("{} to the right ({})", files(to_right), human(t.bytes_to_right)));
    line(to_left, format!("{} to the left ({})", files(to_left), human(t.bytes_to_left)));
    line(t.delete_right, format!("{} deleted on the right ({})", files(t.delete_right), human(t.bytes_deleted_right)));
    line(t.delete_left, format!("{} deleted on the left ({})", files(t.delete_left), human(t.bytes_deleted_left)));
    let moves = t.move_left + t.move_right;
    line(moves, format!("{} renamed or moved", files(moves)));
    line(t.keep_both, format!("{}: both versions kept", files(t.keep_both)));
    let folders = t.create_folders_left + t.create_folders_right + t.delete_folders_left + t.delete_folders_right;
    line(folders, format!("{folders} folder changes"));
    line(t.unresolved_conflicts, format!("{} conflicts waiting for your choice", t.unresolved_conflicts));
    line(t.blocked, format!("{} that cannot be handled safely", items(t.blocked as usize)));
    if out.is_empty() {
        out.push(format!("Already in step: {} are equal.", files(equal_files)));
    } else {
        out.push(format!("{} to transfer in all", human(t.bytes_to_transfer())));
        out.push(format!("{} already equal", files(equal_files)));
    }
    out
}

/// The first safety guard that would stop these plans (SYNC-8).
pub fn guard_stop(plans: &[Plan], job: &SyncJob) -> Option<GuardStop> {
    plans.iter().find_map(|p| p.guard(&job.guard))
}

/// What "Synchronize" does next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunDecision {
    /// Nothing would change.
    NothingToDo,
    /// Ask first; run only with an explicit override.
    AskGuard(GuardStop),
    Run {
        override_guard: bool,
    },
}

/// `confirmed` is true only after the person chose "Delete anyway" for these plans.
pub fn decide_run(plans: &[Plan], job: &SyncJob, confirmed: bool) -> RunDecision {
    if plans.iter().all(|p| p.totals().operations() == 0) {
        return RunDecision::NothingToDo;
    }
    match guard_stop(plans, job) {
        Some(stop) if !confirmed => RunDecision::AskGuard(stop),
        Some(_) => RunDecision::Run { override_guard: true },
        None => RunDecision::Run { override_guard: false },
    }
}

/// Apply a direction to several rows. Returns how many changed and the first reason one could not.
pub fn redirect(plan: &mut Plan, rows: impl IntoIterator<Item = u32>, direction: Direction) -> (usize, Option<String>) {
    let (mut changed, mut problem) = (0, None);
    for row in rows {
        match plan.set_direction(row as usize, direction) {
            Ok(()) => changed += 1,
            Err(e) => {
                problem.get_or_insert(e.to_string());
            }
        }
    }
    (changed, problem)
}

/// A "keep both" row that waits for the next run. That is not a failure:
/// nothing was lost and the next run does it.
fn for_next_run(p: &ls_sync::Problem) -> bool {
    p.message == ls_sync::NAME_TAKEN
}

/// The report after a run, in plain lines (the first is the headline).
pub fn report_lines(r: &SyncReport) -> Vec<String> {
    let mut out = vec![];
    let place = format!("{}  ↔  {}", r.pair.left, r.pair.right);
    let next_run = r.skipped.iter().filter(|p| for_next_run(p)).count();
    if r.planned.operations() == 0 && r.failed.is_empty() {
        out.push(format!("{place}: already in step, nothing to do."));
    } else {
        out.push(format!(
            "{place}: {} done, {} failed, {} skipped.",
            items(r.completed as usize),
            r.failed.len(),
            r.skipped.len() - next_run
        ));
    }
    if next_run > 0 {
        out.push(format!(
            "{} will be handled on the next run: a conflict copy with the same name was already there, so both copies were left as they are.",
            items(next_run)
        ));
    }
    if r.unresolved_conflicts > 0 {
        out.push(format!("{} conflicts were left alone: both sides changed.", r.unresolved_conflicts));
    }
    if r.blocked > 0 {
        out.push(format!("{} were left alone because they cannot be handled safely.", items(r.blocked as usize)));
    }
    if r.versions_pruned > 0 {
        out.push(format!("{} old versions were removed by the retention rule.", r.versions_pruned));
    }
    out.extend(r.warnings.iter().map(|w| format!("Note: {w}")));
    for p in r.failed.iter().take(50) {
        out.push(format!("Failed: {}: {}", p.path, p.message));
    }
    if r.failed.len() > 50 {
        out.push(format!("… and {} more failed", r.failed.len() - 50));
    }
    for p in r.skipped.iter().filter(|p| for_next_run(p)).take(50) {
        out.push(format!("Next run: {}", p.path));
    }
    for p in r.skipped.iter().filter(|p| !for_next_run(p)).take(50) {
        out.push(format!("Skipped: {}: {}", p.path, p.message));
    }
    if r.skipped.len() - next_run > 50 {
        out.push(format!("… and {} more skipped", r.skipped.len() - next_run - 50));
    }
    out
}

/// What a scheduled run leaves on the job's row when it needs a person. `None`: all went well.
pub fn attention_after(result: &Result<Vec<SyncReport>, SyncError>) -> Option<String> {
    match result {
        Ok(reports) => {
            let failed: usize = reports.iter().map(|r| r.failed.len()).sum();
            let skipped: usize = reports.iter().map(|r| r.skipped.iter().filter(|p| !for_next_run(p)).count()).sum();
            let conflicts: u64 = reports.iter().map(|r| r.unresolved_conflicts).sum();
            let mut parts = vec![];
            if failed > 0 {
                parts.push(format!("{} failed", items(failed)));
            }
            if skipped > 0 {
                parts.push(format!("{} skipped", items(skipped)));
            }
            if conflicts > 0 {
                parts.push(format!("{conflicts} conflicts need your choice"));
            }
            (!parts.is_empty()).then(|| {
                format!("The last automatic run did not finish everything: {}. Compare to see them.", parts.join(", "))
            })
        }
        Err(SyncError::Guard(stop)) => Some(format!("The automatic run was stopped before changing anything. {stop}")),
        Err(SyncError::Cancelled) => None,
        Err(e) => Some(format!("The automatic run could not start: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_conflict_copy_that_waits_for_the_next_run_is_not_a_problem() {
        let problem = |path: &str, message: &str| ls_sync::Problem { path: path.into(), message: message.into() };
        let planned = ls_sync::Totals { keep_both: 2, create_right: 1, ..Default::default() };
        let mut report = SyncReport {
            job_name: "pair".into(),
            pair: ls_sync::FolderPair::new(at("C:/a"), at("D:/b")),
            engine_job: Some(1),
            job_state: Some(ls_engine::JobState::Done),
            planned,
            completed: 2,
            failed: vec![],
            skipped: vec![problem("notes.txt", ls_sync::NAME_TAKEN)],
            unresolved_conflicts: 0,
            blocked: 0,
            unreadable: 0,
            versions_pruned: 0,
            warnings: vec![],
        };
        let lines = report_lines(&report);
        assert!(lines[0].ends_with(": 2 items done, 0 failed, 0 skipped."), "{lines:#?}");
        assert_eq!(
            lines[1],
            "1 item will be handled on the next run: a conflict copy with the same name was already there, so both copies were left as they are."
        );
        assert_eq!(lines[2], "Next run: notes.txt");
        assert!(!lines.iter().any(|l| l.starts_with("Skipped:") || l.starts_with("Failed:")), "{lines:#?}");
        // An automatic run that only has such rows did not go wrong.
        assert_eq!(attention_after(&Ok(vec![report.clone()])), None);

        // A real skip beside it is still counted and named as one.
        report.skipped.push(problem("b.txt", "changed since the comparison"));
        let lines = report_lines(&report);
        assert!(lines[0].ends_with(": 2 items done, 0 failed, 1 skipped."), "{lines:#?}");
        assert!(lines.contains(&"Skipped: b.txt: changed since the comparison".to_string()), "{lines:#?}");
        let note = attention_after(&Ok(vec![report])).unwrap();
        assert!(note.contains("1 item skipped") && !note.contains("2 items"), "{note}");
    }

    fn at(s: &str) -> Location {
        Location::local(VPath::parse(s).unwrap())
    }

    fn job(triggers: Vec<Trigger>) -> SyncJob {
        let mut j = SyncJob::new("nightly", at("C:/a"), at("D:/b"), Mode::Mirror);
        j.automation = Automation { enabled: true, run_missed: true, triggers };
        j
    }

    const HOUR: i64 = 3_600_000;

    #[test]
    fn a_job_is_due_when_its_time_has_come_and_it_is_not_busy() {
        let every_hour = job(vec![Trigger::Interval { every_secs: 3600 }]);
        let now = 1_000 * HOUR;
        let prev = now - 5_000;
        assert!(is_due(&every_hour, prev, now, None, 0, false), "never ran: due at once");
        assert!(!is_due(&every_hour, prev, now, None, 0, true), "not while it runs or its preview is open");
        assert!(!is_due(&every_hour, prev, now, Some(now - HOUR / 2), 0, false));
        assert!(is_due(&every_hour, prev, now, Some(now - HOUR), 0, false));

        // 1000 h after the epoch is 16:00 UTC. A daily job at 17:00 last run yesterday is not due yet...
        let daily = job(vec![Trigger::Daily { at: TimeOfDay::new(17, 0) }]);
        assert!(!is_due(&daily, prev, now, Some(now - 20 * HOUR), 0, false));
        // ...but in a zone two hours ahead it is already 18:00 there.
        assert!(is_due(&daily, prev, now, Some(now - 20 * HOUR), 7200, false));
        // A missed time is caught up only when the job says so.
        let mut strict = daily.clone();
        strict.automation.run_missed = false;
        assert!(is_due(&daily, prev, now, Some(now - 48 * HOUR), 0, false));
        assert!(!is_due(&strict, prev, now, Some(now - 48 * HOUR), 0, false));

        // A time of day that passes between two checks is caught, catching up or not.
        let mut at_four = strict.clone();
        at_four.automation.triggers = vec![Trigger::Daily { at: TimeOfDay::new(16, 0) }];
        assert!(is_due(&at_four, prev, now, None, 0, false));
        assert!(is_due(&at_four, prev, now, Some(now - 24 * HOUR), 0, false));
        assert!(!is_due(&at_four, prev, now, Some(now), 0, false), "not twice");
        assert!(!is_due(&at_four, now + 1, now + 5_000, None, 0, false));

        let mut off = every_hour.clone();
        off.automation.enabled = false;
        assert!(!is_due(&off, prev, now, None, 0, false));
        // Folder changes alone never make the timer fire.
        assert!(!is_due(&job(vec![Trigger::OnChange { settle_secs: 5 }]), prev, now, None, 0, false));
    }

    #[test]
    fn next_run_wording() {
        let now = 1_000 * HOUR;
        let mut j = job(vec![Trigger::Interval { every_secs: 3600 }]);
        assert_eq!(next_run_text(&j, now, None, 0, true), "Running now");
        assert_eq!(next_run_text(&j, now, None, 0, false), "Next run: within a minute");
        assert!(next_run_text(&j, now, Some(now), 0, false).starts_with("Next run: 19"), "a date");
        j.automation.triggers = vec![Trigger::OnChange { settle_secs: 5 }];
        assert_eq!(next_run_text(&j, now, None, 0, false), "No timer is set");
        j.pairs = vec![FolderPair::new(Location::new("a", VPath::root()), Location::new("b", VPath::root()))];
        assert!(next_run_text(&j, now, None, 0, false).contains("not watched in this build"));
        j.automation.enabled = false;
        assert_eq!(next_run_text(&j, now, None, 0, false), "Only when you start it");
        assert_eq!(trigger_text(&Trigger::Interval { every_secs: 7200 }), "every 2 hours");
        assert_eq!(trigger_text(&Trigger::Interval { every_secs: 900 }), "every 15 minutes");
        assert_eq!(
            trigger_text(&Trigger::Weekly { days: vec![Weekday::Sat, Weekday::Mon], at: TimeOfDay::new(6, 5) }),
            "on Mon, Sat at 06:05"
        );
    }

    #[test]
    fn folder_changes_wait_for_quiet_and_ignore_our_own_writes() {
        let mut w = ChangeWatch::default();
        assert!(!w.is_due(10_000, 5));
        w.changed(10_000, false);
        w.changed(12_000, false);
        assert!(!w.is_due(16_000, 5), "5 s of quiet counted from the last change");
        assert!(w.is_due(17_000, 5));
        w.started();
        w.changed(17_500, true);
        assert!(!w.is_due(60_000, 5), "changes made by the run itself do not start another");
        w.finished(20_000);
        w.changed(20_000 + OWN_WRITES_MS - 1, false);
        assert!(!w.is_due(60_000, 5), "late notifications of the run's writes are ignored");
        w.changed(20_000 + OWN_WRITES_MS, false);
        assert!(w.is_due(60_000, 5));
    }

    #[test]
    fn automation_form_round_trips() {
        for trigger in [
            Trigger::Interval { every_secs: 1800 },
            Trigger::Interval { every_secs: 7200 },
            Trigger::Daily { at: TimeOfDay::new(2, 30) },
            Trigger::Weekly { days: vec![Weekday::Mon, Weekday::Fri], at: TimeOfDay::new(18, 0) },
            Trigger::OnChange { settle_secs: 15 },
        ] {
            let a = Automation { enabled: true, run_missed: false, triggers: vec![trigger] };
            assert_eq!(AutomationForm::from_automation(&a).build(&a), Ok(a.clone()), "{a:?}");
        }
        let f = AutomationForm { enabled: true, ..Default::default() };
        let e = |f: AutomationForm| f.build(&Automation::default()).unwrap_err();
        assert!(e(AutomationForm { every: "0".into(), ..f.clone() }).contains("whole number of minutes"));
        assert!(
            e(AutomationForm { kind: TriggerKind::Daily, at: "25:00".into(), ..f.clone() }).contains("is not a time")
        );
        assert!(
            e(AutomationForm { kind: TriggerKind::Weekly, days: [false; 7], ..f.clone() }).contains("at least one day")
        );
        assert!(
            e(AutomationForm { kind: TriggerKind::OnChange, settle_secs: "".into(), ..f.clone() }).contains("seconds")
        );
        // Switching it off keeps the trigger for later; further triggers from the file survive an edit.
        let two = Automation {
            enabled: true,
            run_missed: true,
            triggers: vec![Trigger::Interval { every_secs: 60 }, Trigger::OnChange { settle_secs: 9 }],
        };
        let off = AutomationForm { enabled: false, ..AutomationForm::from_automation(&two) }.build(&two).unwrap();
        assert!(!off.enabled && off.triggers == two.triggers);
        let edited = AutomationForm { every: "5".into(), ..AutomationForm::from_automation(&two) }.build(&two).unwrap();
        assert_eq!(edited.triggers, [Trigger::Interval { every_secs: 300 }, Trigger::OnChange { settle_secs: 9 }]);
    }

    fn form() -> JobForm {
        JobForm { name: "footage".into(), pairs: vec![("C:\\a".into(), "media:backup/a".into())], ..Default::default() }
    }

    #[test]
    fn the_form_becomes_a_job_and_back() {
        let j = form().build(&blank_job()).unwrap();
        assert_eq!(j.name, "footage");
        assert_eq!(j.pairs, [FolderPair::new(at("C:/a"), Location::new("media", VPath::parse("backup/a").unwrap()))]);
        assert_eq!((j.mode, j.compare, j.conflicts), (Mode::TwoWay, CompareBy::TimeAndSize, ConflictRule::Ask));
        assert_eq!(j.guard, GuardLimits::default());
        assert_eq!(j.deleted, DeletionPolicy::RecycleBin);
        assert!(!j.automation.enabled);
        assert_eq!(JobForm::from_job(&j).build(&j).unwrap(), j);

        let rich = JobForm {
            mode: Mode::Mirror,
            compare: CompareBy::Content,
            include: "*.mov; *.mxf".into(),
            exclude: "/cache/|*.tmp".into(),
            min_size: "1k".into(),
            deleted: DeletedChoice::Versioning,
            versions_folder: "D:\\old".into(),
            keep_days: "30".into(),
            keep_max: "5".into(),
            conflicts: ConflictRule::KeepBoth,
            guard_percent: "10".into(),
            guard_count: "0".into(),
            guard_empty_root: false,
            ..form()
        };
        let j = rich.build(&blank_job()).unwrap();
        assert_eq!(j.filters.include, ["*.mov", "*.mxf"]);
        assert_eq!(j.filters.exclude, ["/cache/", "*.tmp"]);
        assert_eq!(j.filters.min_size, Some(1024));
        assert_eq!(
            j.deleted,
            DeletionPolicy::Versioning {
                folder: at("D:/old"),
                keep: Retention { max_age_days: Some(30), min_count: None, max_count: Some(5) }
            }
        );
        assert_eq!(j.guard, GuardLimits { max_delete_percent: 10, max_delete_count: 0, stop_on_empty_root: false });
        assert_eq!(JobForm::from_job(&j).build(&j).unwrap(), j);
        // What the form does not show is kept.
        let mut base = j.clone();
        base.description = "kept".into();
        base.detect_moves = false;
        base.time_tolerance_secs = 7;
        let again = JobForm::from_job(&base).build(&base).unwrap();
        assert_eq!((again.description.as_str(), again.detect_moves, again.time_tolerance_secs), ("kept", false, 7));
    }

    #[test]
    fn form_mistakes_are_named() {
        let e = |f: JobForm| f.build(&blank_job()).unwrap_err();
        assert_eq!(e(JobForm { name: " ".into(), ..form() }), "Give the job a name.");
        assert!(e(JobForm { pairs: vec![], ..form() }).contains("Add a pair of folders"));
        assert!(
            e(JobForm { pairs: vec![("C:\\a".into(), "".into())], ..form() }).starts_with("The right folder is needed")
        );
        assert!(e(JobForm { pairs: vec![("C:\\a".into(), "C:\\a\\inner".into())], ..form() }).contains("overlap"));
        assert!(e(JobForm { guard_percent: "150".into(), ..form() }).contains("0 to 100"));
        assert!(e(JobForm { max_size: "big".into(), ..form() }).contains("is not a size"));
        assert!(
            e(JobForm { deleted: DeletedChoice::Versioning, ..form() }).starts_with("The versions folder is needed")
        );
        assert!(
            e(JobForm { pairs: vec![("C:\\a".into(), "D:\\b".into()), ("C:\\c".into(), "".into())], ..form() })
                .starts_with("The right folder of pair 2 is needed")
        );
        // A second pair left empty is simply dropped.
        let two = JobForm { pairs: vec![("C:\\a".into(), "D:\\b".into()), ("".into(), " ".into())], ..form() };
        assert_eq!(two.build(&blank_job()).unwrap().pairs.len(), 1);
    }

    #[test]
    fn filters_are_tried_on_a_sample() {
        let item = |rel: &str, is_dir: bool| SampleItem { rel: rel.into(), is_dir, size: 10, mtime_ms: None };
        let sample = [item("a.mov", false), item("cache", true), item("cache/x.tmp", false), item("notes.txt", false)];
        let f = |include: &str, exclude: &str| {
            let form = JobForm { include: include.into(), exclude: exclude.into(), ..form() };
            filter_counts(&form.filters(&Filters::default()).unwrap(), &sample, 0)
        };
        assert_eq!(f("", ""), Ok((4, 0)));
        assert_eq!(f("", "/cache/"), Ok((2, 2)));
        assert_eq!(f("*.mov", ""), Ok((1, 3)));
        assert_eq!(copy_name("a", |_| false), "a (copy)");
        assert_eq!(copy_name("a", |n| n == "a (copy)" || n == "a (copy 2)"), "a (copy 3)");
    }

    #[test]
    fn mode_descriptions_say_what_may_be_deleted() {
        assert!(mode_description(&Mode::Mirror).contains("only on the right are deleted"));
        assert!(mode_description(&Mode::Update).contains("Nothing is ever deleted"));
        assert!(mode_description(&Mode::TwoWay).contains("deleted on the other too"));
    }

    #[test]
    fn totals_header() {
        let t = Totals {
            create_right: 2,
            update_right: 1,
            bytes_to_right: 3 * 1024,
            delete_right: 1,
            bytes_deleted_right: 512,
            unresolved_conflicts: 1,
            ..Default::default()
        };
        assert_eq!(
            totals_lines(&t, 7),
            [
                "3 files to the right (3.0 KiB)",
                "1 file deleted on the right (512 bytes)",
                "1 conflicts waiting for your choice",
                "3.0 KiB to transfer in all",
                "7 files already equal"
            ]
        );
        assert_eq!(totals_lines(&Totals::default(), 4), ["Already in step: 4 files are equal."]);
    }
}
