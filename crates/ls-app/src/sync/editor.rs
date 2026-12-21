//! The form for one sync job.

use super::center::{SyncCenter, now_ms};
use super::model::{
    AutomationForm, DeletedChoice, JobForm, SampleItem, TriggerKind, WEEKDAYS, filter_counts, mode_description,
    parse_folder, watchable,
};
use crate::bridge::{Core, Shared};
use crate::files::model::{display_path, home_location, typed_remote};
use crate::ui;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::radio::{Radio, RadioGroup};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, StyledExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, ClickEvent, Context, Entity, EventEmitter, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, Styled as _, Subscription, Task, Window, div, px,
};
use ls_sync::{CompareBy, ConflictRule, Mode, SyncJob};

/// The most items read from the left folder to try the filters on.
const SAMPLE_MAX: usize = 5000;

const MODES: [(Mode, &str); 3] =
    [(Mode::TwoWay, "mode-two-way"), (Mode::Mirror, "mode-mirror"), (Mode::Update, "mode-update")];

const COMPARE: [(CompareBy, &str, &str); 3] = [
    (CompareBy::TimeAndSize, "compare-time", "Date and size (fast)"),
    (CompareBy::Size, "compare-size", "Size only"),
    (CompareBy::Content, "compare-content", "Content (slow: uses checksums, or reads the files)"),
];

const DELETED: [(DeletedChoice, &str, &str); 3] = [
    (DeletedChoice::RecycleBin, "deleted-recycle", "Move them to the recycle bin, where the storage has one"),
    (DeletedChoice::Versioning, "deleted-versions", "Move them to a versions folder, with the date in the name"),
    (DeletedChoice::Permanent, "deleted-permanent", "Delete them for good"),
];

const CONFLICTS: [(ConflictRule, &str, &str); 3] = [
    (ConflictRule::Ask, "sync-conflict-ask", "Leave it alone and show it in the preview, so you choose"),
    (ConflictRule::KeepNewer, "sync-conflict-newer", "Keep the newer file"),
    (ConflictRule::KeepBoth, "sync-conflict-both", "Keep both: one of them gets a second name"),
];

const TRIGGERS: [(TriggerKind, &str, &str); 4] = [
    (TriggerKind::Interval, "auto-interval", "Every so often"),
    (TriggerKind::Daily, "auto-daily", "Every day at a set time"),
    (TriggerKind::Weekly, "auto-weekly", "On chosen days of the week at a set time"),
    (TriggerKind::OnChange, "auto-change", "When something changes in the folders"),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditorEvent {
    Saved(String),
    Cancelled,
}

struct PairInputs {
    left: Entity<InputState>,
    right: Entity<InputState>,
}

enum Sample {
    NotRead,
    Reading,
    Read { items: Vec<SampleItem>, more: bool, from: String },
    Failed(String),
}

pub struct JobEditor {
    center: Entity<SyncCenter>,
    /// The job as saved, for the settings this form does not show.
    base: SyncJob,
    /// The name the job is saved under; `None` for a new job.
    old_name: Option<String>,
    name: Entity<InputState>,
    pairs: Vec<PairInputs>,
    mode: Mode,
    compare: CompareBy,
    include: Entity<InputState>,
    exclude: Entity<InputState>,
    min_size: Entity<InputState>,
    max_size: Entity<InputState>,
    deleted: DeletedChoice,
    versions_folder: Entity<InputState>,
    keep_days: Entity<InputState>,
    keep_min: Entity<InputState>,
    keep_max: Entity<InputState>,
    conflicts: ConflictRule,
    guard_percent: Entity<InputState>,
    guard_count: Entity<InputState>,
    guard_empty_root: bool,
    auto: AutomationForm,
    every: Entity<InputState>,
    at: Entity<InputState>,
    settle: Entity<InputState>,
    sample: Sample,
    sample_task: Option<Task<()>>,
    message: Option<SharedString>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<EditorEvent> for JobEditor {}

fn input(
    value: impl Into<SharedString>,
    placeholder: &'static str,
    window: &mut Window,
    cx: &mut Context<JobEditor>,
) -> Entity<InputState> {
    let value: SharedString = value.into();
    cx.new(|cx| InputState::new(window, cx).placeholder(placeholder).default_value(value))
}

impl JobEditor {
    /// `old_name`: the saved job being edited, or `None` when `job` is new (or a copy).
    pub fn new(
        job: SyncJob,
        old_name: Option<String>,
        center: Entity<SyncCenter>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let f = JobForm::from_job(&job);
        let include = input(f.include.clone(), "Everything. Example: *.mov; *.mxf", window, cx);
        let exclude = input(f.exclude.clone(), "Nothing. Example: *.tmp; /cache/", window, cx);
        // The filter preview follows typing.
        let mut subscriptions = vec![];
        for field in [&include, &exclude] {
            subscriptions.push(cx.subscribe(field, |_, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            }));
        }
        let mut this = Self {
            center,
            old_name,
            name: input(f.name.clone(), "For example: Footage to the NAS", window, cx),
            pairs: vec![],
            mode: f.mode,
            compare: f.compare,
            include,
            exclude,
            min_size: input(f.min_size.clone(), "No lower limit. Example: 10k", window, cx),
            max_size: input(f.max_size.clone(), "No upper limit. Example: 4G", window, cx),
            deleted: f.deleted,
            versions_folder: input(f.versions_folder.clone(), "For example D:\\Old versions", window, cx),
            keep_days: input(f.keep_days.clone(), "Keep forever", window, cx),
            keep_min: input(f.keep_min.clone(), "No minimum", window, cx),
            keep_max: input(f.keep_max.clone(), "No maximum", window, cx),
            conflicts: f.conflicts,
            guard_percent: input(f.guard_percent.clone(), "0 to 100", window, cx),
            guard_count: input(f.guard_count.clone(), "0 turns it off", window, cx),
            guard_empty_root: f.guard_empty_root,
            every: input(f.automation.every.clone(), "30", window, cx),
            at: input(f.automation.at.clone(), "02:00", window, cx),
            settle: input(f.automation.settle_secs.clone(), "10", window, cx),
            auto: f.automation,
            sample: Sample::NotRead,
            sample_task: None,
            message: None,
            base: job,
            _subscriptions: subscriptions,
        };
        if f.pairs.is_empty() {
            this.add_pair("", "", window, cx);
        }
        for (left, right) in &f.pairs {
            this.add_pair(left, right, window, cx);
        }
        this
    }

    fn add_pair(&mut self, left: &str, right: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.pairs.push(PairInputs {
            left: input(left.to_string(), "A folder, or name:folder on a saved remote", window, cx),
            right: input(right.to_string(), "A folder, or name:folder on a saved remote", window, cx),
        });
        cx.notify();
    }

    /// Everything on the form as typed.
    pub fn form(&self, cx: &App) -> JobForm {
        let text = |f: &Entity<InputState>| f.read(cx).value().to_string();
        JobForm {
            name: text(&self.name),
            pairs: self.pairs.iter().map(|p| (text(&p.left), text(&p.right))).collect(),
            mode: self.mode,
            compare: self.compare,
            include: text(&self.include),
            exclude: text(&self.exclude),
            min_size: text(&self.min_size),
            max_size: text(&self.max_size),
            deleted: self.deleted,
            versions_folder: text(&self.versions_folder),
            keep_days: text(&self.keep_days),
            keep_min: text(&self.keep_min),
            keep_max: text(&self.keep_max),
            conflicts: self.conflicts,
            guard_percent: text(&self.guard_percent),
            guard_count: text(&self.guard_count),
            guard_empty_root: self.guard_empty_root,
            automation: AutomationForm {
                every: text(&self.every),
                at: text(&self.at),
                settle_secs: text(&self.settle),
                ..self.auto.clone()
            },
        }
    }

    pub fn save(&mut self, cx: &mut Context<Self>) {
        let remotes = Shared::get(cx).read(cx).remotes.clone();
        let form = self.form(cx);
        let built = no_bare_server(&form, &remotes).and_then(|()| form.build(&self.base));
        let saved = built.and_then(|job| {
            let name = job.name.clone();
            let old = self.old_name.clone();
            self.center.update(cx, |c, cx| c.save_job(old.as_deref(), job, cx)).map(|_| name)
        });
        match saved {
            Ok(name) => cx.emit(EditorEvent::Saved(name)),
            Err(e) => {
                self.message = Some(e.into());
                cx.notify();
            }
        }
    }

    /// Read part of the first left folder to try the filters on (SYNC-12).
    fn read_sample(&mut self, cx: &mut Context<Self>) {
        let typed = self.pairs.first().map(|p| p.left.read(cx).value().to_string()).unwrap_or_default();
        let root = match parse_folder(&typed, "The left folder") {
            Ok(root) => root,
            Err(e) => {
                self.sample = Sample::Failed(e);
                return cx.notify();
            }
        };
        let core = Core::get(cx).clone();
        let engine = core.engine.clone();
        let from = display_path(&root);
        let work = core.spawn(async move {
            use futures::StreamExt as _;
            let backend = engine.backend(&root.remote).await?;
            let mut stream = backend.list(&root.path, true);
            let mut items = vec![];
            while let Some(batch) = stream.next().await {
                for e in batch? {
                    let Some(rel) = e.path.strip_prefix(&root.path) else { continue };
                    if items.len() == SAMPLE_MAX {
                        return Ok((items, true));
                    }
                    items.push(SampleItem {
                        rel: rel.as_str().to_string(),
                        is_dir: e.is_dir(),
                        size: e.size,
                        mtime_ms: e.mtime_ms,
                    });
                }
            }
            Ok::<_, ls_vfs::Error>((items, false))
        });
        self.sample = Sample::Reading;
        self.sample_task = Some(cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                this.sample = match result {
                    Ok(Ok((items, more))) => Sample::Read { items, more, from },
                    Ok(Err(e)) => Sample::Failed(format!("The left folder could not be read: {}", e.message)),
                    Err(e) => Sample::Failed(format!("Reading the left folder stopped unexpectedly ({e}).")),
                };
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// What the filters as typed do to the sample: `(text, is a problem)`.
    fn filter_preview(&self, cx: &App) -> Option<(String, bool)> {
        match &self.sample {
            Sample::NotRead => None,
            Sample::Reading => Some(("Reading the left folder…".into(), false)),
            Sample::Failed(e) => Some((e.clone(), true)),
            Sample::Read { items, more, from } => {
                let counted = self
                    .form(cx)
                    .filters(&self.base.filters)
                    .and_then(|filters| filter_counts(&filters, items, now_ms()));
                Some(match counted {
                    Ok((kept, left_out)) => {
                        let first = if *more { "the first " } else { "" };
                        (
                            format!(
                                "Of {first}{} items in {from}, {kept} are included and {left_out} are left out.",
                                items.len()
                            ),
                            false,
                        )
                    }
                    Err(e) => (e, true),
                })
            }
        }
    }

    fn place_button(&self, id: SharedString, field: &Entity<InputState>) -> impl IntoElement + use<> {
        let field = field.clone();
        Button::new(id)
            .small()
            .ghost()
            .label("Place")
            .tooltip("Start from this computer or a saved remote")
            .dropdown_menu(move |menu, _, cx| {
                let put = |text: String| {
                    let field = field.clone();
                    move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                        field.update(cx, |f, cx| f.set_value(text.clone(), window, cx));
                    }
                };
                let mut menu = menu.item(
                    PopupMenuItem::new("This computer: home folder").on_click(put(display_path(&home_location()))),
                );
                let remotes: Vec<String> =
                    Shared::get(cx).read(cx).remotes.list.iter().map(|r| r.name.clone()).collect();
                if remotes.is_empty() {
                    menu = menu.separator().label("No remotes saved yet. Add one on the Remotes page.");
                } else {
                    menu = menu.separator();
                    for name in remotes {
                        menu =
                            menu.item(PopupMenuItem::new(format!("Remote: {name}")).on_click(put(format!("{name}:"))));
                    }
                }
                menu
            })
    }
}

/// `nas:` opens the start folder on the Files page, but in a sync job it would be
/// the top of the server. Rather than guess, ask for the folder; `nas:/` says the top.
fn no_bare_server(form: &JobForm, remotes: &ls_config::Remotes) -> Result<(), String> {
    let bare = form
        .pairs
        .iter()
        .flat_map(|(left, right)| [left, right])
        .chain([&form.versions_folder])
        .filter_map(|typed| typed_remote(typed))
        .find(|name| remotes.get(name).is_some_and(|r| r.kind.has_start_folder()));
    match bare {
        Some(name) => Err(format!(
            "{name}: does not say which folder. Give it from the top of the server, for example {name}:/home/me/footage."
        )),
        None => Ok(()),
    }
}

fn section(title: &'static str) -> gpui_kit::Div {
    v_flex().gap_3().child(div().text_lg().font_semibold().child(title))
}

fn field(
    label: &'static str,
    hint: &'static str,
    control: impl IntoElement,
    muted: gpui_kit::Hsla,
) -> impl IntoElement {
    h_flex()
        .gap_3()
        .items_start()
        .child(
            v_flex()
                .w(px(260.))
                .flex_shrink_0()
                .child(div().text_sm().child(label))
                .child(div().text_xs().text_color(muted).child(hint)),
        )
        .child(div().w(px(320.)).child(control))
}

impl Render for JobEditor {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (muted, danger, border, warning) = (theme.muted_foreground, theme.danger, theme.border, theme.warning);
        let index_of = |list: &[bool]| list.iter().position(|x| *x);
        let auto = self.auto.clone();
        let filter_preview = self.filter_preview(cx);
        let reading = matches!(self.sample, Sample::Reading);
        let many_pairs = self.pairs.len() > 1;
        let job_watchable = self.form(cx).build(&self.base).map(|j| watchable(&j)).unwrap_or(true);

        let pair_rows: Vec<_> = self
            .pairs
            .iter()
            .enumerate()
            .map(|(n, pair)| {
                let id = |what: &str| SharedString::from(format!("pair-{n}-{what}"));
                h_flex()
                    .gap_2()
                    .child(
                        div().flex_1().min_w_0().child(
                            Input::new(&pair.left)
                                .id(id("left"))
                                .aria_label(format!("Left folder of pair {}", n + 1))
                                .small(),
                        ),
                    )
                    .child(self.place_button(id("left-place"), &pair.left))
                    .child(div().text_color(muted).child("↔"))
                    .child(
                        div().flex_1().min_w_0().child(
                            Input::new(&pair.right)
                                .id(id("right"))
                                .aria_label(format!("Right folder of pair {}", n + 1))
                                .small(),
                        ),
                    )
                    .child(self.place_button(id("right-place"), &pair.right))
                    .when(many_pairs, |this| {
                        this.child(Button::new(id("remove")).small().ghost().label("Remove").on_click(cx.listener(
                            move |this, _, _, cx| {
                                if n < this.pairs.len() && this.pairs.len() > 1 {
                                    this.pairs.remove(n);
                                    cx.notify();
                                }
                            },
                        )))
                    })
            })
            .collect();

        let folders = section("Folders")
            .child(field(
                "Name",
                "How the job is listed, and what `lsync sync` calls it.",
                Input::new(&self.name).id("job-name").aria_label("Name").small(),
                muted,
            ))
            .child(
                h_flex()
                    .gap_2()
                    .text_xs()
                    .text_color(muted)
                    .child(div().flex_1().child("Left folder"))
                    .child(div().flex_1().child("Right folder")),
            )
            .children(pair_rows)
            .child(
                h_flex().child(
                    Button::new("pair-add")
                        .small()
                        .label("Add another pair of folders")
                        .on_click(cx.listener(|this, _, window, cx| this.add_pair("", "", window, cx))),
                ),
            );

        let custom = matches!(self.mode, Mode::Custom(_));
        let mode = section("What to do")
            .child(
                RadioGroup::vertical("mode")
                    .children(MODES.map(|(mode, id)| Radio::new(id).label(mode_description(&mode))))
                    .selected_index(index_of(&MODES.map(|m| m.0 == self.mode)))
                    .on_change(cx.listener(|this, ix: &usize, _, cx| {
                        this.mode = MODES[*ix].0;
                        cx.notify();
                    })),
            )
            .when(custom, |this| {
                this.child(
                    ui::outcome(
                        "custom-actions",
                        false,
                        "This job uses custom actions set in the jobs file. Choosing one of the three above replaces them.",
                    )
                    .text_sm()
                    .text_color(warning),
                )
            })
            .child(div().text_sm().pt_2().child("Files are the same when they have the same"))
            .child(
                RadioGroup::horizontal("compare")
                    .children(COMPARE.map(|(_, id, label)| Radio::new(id).label(label)))
                    .selected_index(index_of(&COMPARE.map(|c| c.0 == self.compare)))
                    .on_change(cx.listener(|this, ix: &usize, _, cx| {
                        this.compare = COMPARE[*ix].0;
                        cx.notify();
                    })),
            );

        let filters = section("Which files")
            .child(field(
                "Include only",
                "Patterns separated by semicolons. Empty means everything.",
                Input::new(&self.include).id("filter-include").aria_label("Include only").small(),
                muted,
            ))
            .child(field(
                "Leave out",
                "Patterns separated by semicolons. /name/ is a folder at the top.",
                Input::new(&self.exclude).id("filter-exclude").aria_label("Leave out").small(),
                muted,
            ))
            .child(field(
                "Smallest file",
                "For example 10k. Empty means no limit.",
                Input::new(&self.min_size).id("filter-min").aria_label("Smallest file").small(),
                muted,
            ))
            .child(field(
                "Largest file",
                "For example 4G. Empty means no limit.",
                Input::new(&self.max_size).id("filter-max").aria_label("Largest file").small(),
                muted,
            ))
            .child(
                h_flex()
                    .gap_3()
                    .child(
                        Button::new("filter-try")
                            .small()
                            .label("Try the filters on the left folder")
                            .disabled(reading)
                            .on_click(cx.listener(|this, _, _, cx| this.read_sample(cx))),
                    )
                    .when_some(filter_preview, |this, (text, problem)| {
                        this.child(if problem {
                            ui::outcome("filter-preview", false, text).text_sm().text_color(danger)
                        } else {
                            ui::text("filter-preview", text).text_sm().text_color(muted)
                        })
                    }),
            );

        let deleted = section("Deleted and replaced files")
            .child(
                RadioGroup::vertical("deleted")
                    .children(DELETED.map(|(_, id, label)| Radio::new(id).label(label)))
                    .selected_index(index_of(&DELETED.map(|d| d.0 == self.deleted)))
                    .on_change(cx.listener(|this, ix: &usize, _, cx| {
                        this.deleted = DELETED[*ix].0;
                        cx.notify();
                    })),
            )
            .when(self.deleted == DeletedChoice::Versioning, |this| {
                this.child(field(
                    "Versions folder",
                    "Where old versions go. It must be outside the two folders.",
                    Input::new(&self.versions_folder).id("versions-folder").aria_label("Versions folder").small(),
                    muted,
                ))
                .child(field(
                    "Remove versions older than",
                    "Days. Empty keeps them forever.",
                    Input::new(&self.keep_days).id("keep-days").aria_label("Remove versions older than").small(),
                    muted,
                ))
                .child(field(
                    "Always keep at least",
                    "Versions of each file, however old.",
                    Input::new(&self.keep_min).id("keep-min").aria_label("Always keep at least").small(),
                    muted,
                ))
                .child(field(
                    "Keep at most",
                    "Versions of each file.",
                    Input::new(&self.keep_max).id("keep-max").aria_label("Keep at most").small(),
                    muted,
                ))
            })
            .child(div().text_sm().pt_2().child("When a file changed on both sides"))
            .child(
                RadioGroup::vertical("sync-conflict")
                    .children(CONFLICTS.map(|(_, id, label)| Radio::new(id).label(label)))
                    .selected_index(index_of(&CONFLICTS.map(|c| c.0 == self.conflicts)))
                    .on_change(cx.listener(|this, ix: &usize, _, cx| {
                        this.conflicts = CONFLICTS[*ix].0;
                        cx.notify();
                    })),
            );

        let guard = section("Protection against deleting too much")
            .child(div().text_sm().text_color(muted).child(
                "A run that would go past a limit stops before changing anything and asks you first. Automatic runs never go past it.",
            ))
            .child(field(
                "Stop above this share of a side's files",
                "Percent, 0 to 100. 0 turns this check off.",
                Input::new(&self.guard_percent).id("guard-percent").aria_label("Stop above this share of a side's files").small(),
                muted,
            ))
            .child(field(
                "Stop above this many files",
                "0 turns this check off.",
                Input::new(&self.guard_count).id("guard-count").aria_label("Stop above this many files").small(),
                muted,
            ))
            .child(
                Switch::new("guard-empty-root")
                    .label("Stop when one of the folders is missing or empty (a drive that is not connected)")
                    .checked(self.guard_empty_root)
                    .on_change(cx.listener(|this, on: &bool, _, cx| {
                        this.guard_empty_root = *on;
                        cx.notify();
                    })),
            );

        let automation = section("Running by itself")
            .child(div().text_sm().text_color(muted).child(
                "Automatic runs happen while Lumiere Sync is open. One that fails or is stopped is marked on the job and shown as a message.",
            ))
            .child(
                Switch::new("auto-enabled")
                    .label("Run this job by itself")
                    .checked(auto.enabled)
                    .on_change(cx.listener(|this, on: &bool, _, cx| {
                        this.auto.enabled = *on;
                        cx.notify();
                    })),
            )
            .when(auto.enabled, |this| {
                this.child(
                    RadioGroup::vertical("auto-kind")
                        .children(TRIGGERS.map(|(_, id, label)| Radio::new(id).label(label)))
                        .selected_index(index_of(&TRIGGERS.map(|t| t.0 == auto.kind)))
                        .on_change(cx.listener(|this, ix: &usize, _, cx| {
                            this.auto.kind = TRIGGERS[*ix].0;
                            cx.notify();
                        })),
                )
                .when(auto.kind == TriggerKind::Interval, |this| {
                    this.child(field(
                        "Every",
                        "Counted from the end of the last run.",
                        h_flex()
                            .gap_3()
                            .child(div().w(px(90.)).child(Input::new(&self.every).id("auto-every").aria_label("Every").small()))
                            .child(
                                RadioGroup::horizontal("auto-unit")
                                    .children([
                                        Radio::new("auto-minutes").label("minutes"),
                                        Radio::new("auto-hours").label("hours"),
                                    ])
                                    .selected_index(Some(usize::from(auto.every_hours)))
                                    .on_change(cx.listener(|this, ix: &usize, _, cx| {
                                        this.auto.every_hours = *ix == 1;
                                        cx.notify();
                                    })),
                            ),
                        muted,
                    ))
                })
                .when(matches!(auto.kind, TriggerKind::Daily | TriggerKind::Weekly), |this| {
                    this.child(field(
                        "At",
                        "Hours and minutes on this computer's clock, for example 02:30.",
                        div().w(px(90.)).child(Input::new(&self.at).id("auto-at").aria_label("At").small()),
                        muted,
                    ))
                })
                .when(auto.kind == TriggerKind::Weekly, |this| {
                    this.child(h_flex().gap_3().flex_wrap().children(WEEKDAYS.iter().enumerate().map(|(n, (_, name))| {
                        Checkbox::new(("auto-day", n)).label(*name).checked(auto.days[n]).on_change(cx.listener(
                            move |this, on: &bool, _, cx| {
                                this.auto.days[n] = *on;
                                cx.notify();
                            },
                        ))
                    })))
                })
                .when(auto.kind == TriggerKind::OnChange, |this| {
                    this.child(field(
                        "Quiet time before the run",
                        "Seconds without further changes.",
                        div().w(px(90.)).child(Input::new(&self.settle).id("auto-settle").aria_label("Quiet time before the run").small()),
                        muted,
                    ))
                    .child(
                        ui::text(
                            "auto-change-note",
                            if job_watchable {
                                "Folders on this computer are watched. Folders on a server are not watched in this build: changes made there are picked up at the next run."
                            } else {
                                "Folders on a server are not watched in this build, so this job would never start by itself. Choose a timer instead."
                            },
                        )
                        .text_sm()
                        .text_color(if job_watchable { muted } else { warning }),
                    )
                })
                .when(matches!(auto.kind, TriggerKind::Daily | TriggerKind::Weekly), |this| {
                    this.child(
                        Switch::new("auto-missed")
                            .label("Catch up as soon as possible on a run that was missed")
                            .checked(auto.run_missed)
                            .on_change(cx.listener(|this, on: &bool, _, cx| {
                                this.auto.run_missed = *on;
                                cx.notify();
                            })),
                    )
                })
            });

        let scroll = div().flex_1().min_h_0().child(
            v_flex()
                .id("job-editor-scroll")
                .size_full()
                .p_6()
                .gap_8()
                .child(folders)
                .child(mode)
                .child(filters)
                .child(deleted)
                .child(guard)
                .child(automation)
                .overflow_y_scrollbar(),
        );
        let bar = h_flex()
            .gap_3()
            .px_6()
            .py_3()
            .border_t_1()
            .border_color(border)
            .child(
                Button::new("job-save")
                    .primary()
                    .label("Save job")
                    .on_click(cx.listener(|this, _, _, cx| this.save(cx))),
            )
            .child(
                Button::new("job-cancel")
                    .label("Cancel")
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(EditorEvent::Cancelled))),
            )
            .when_some(self.message.clone(), |this, text| {
                this.child(ui::outcome("job-message", false, text).text_sm().text_color(danger))
            });
        v_flex().id("job-editor").size_full().min_h_0().child(scroll).child(bar)
    }
}
