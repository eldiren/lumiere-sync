//! The Sync page: saved jobs, the job form, and compare → preview → synchronize.

pub mod center;
pub mod editor;
pub mod model;
pub mod preview;

use crate::dialogs;
use crate::format::date;
use crate::ui;
use center::{SharedSync, SyncCenter, now_ms, utc_offset_secs};
use editor::{EditorEvent, JobEditor};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, StyledExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AppContext as _, Context, Entity, InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    Styled as _, Subscription, Window, div,
};
use ls_sync::{FfsImport, SyncJob};
use model::{blank_job, next_run_text, pairs_text, trigger_text};
use preview::{Preview, PreviewEvent};

enum View {
    List,
    Editor(Entity<JobEditor>),
    Preview(Entity<Preview>),
}

pub struct SyncPage {
    center: Entity<SyncCenter>,
    view: View,
    import_path: Entity<InputState>,
    /// What the last FreeFileSync import said, line by line.
    import_notes: Vec<String>,
    message: Option<(bool, SharedString)>,
    _view_subscription: Option<Subscription>,
    _subscriptions: Vec<Subscription>,
}

/// What an import leaves for the person to do, in plain lines.
pub fn import_lines(got: &FfsImport) -> Vec<String> {
    let mut out = vec![];
    for r in &got.remotes_needed {
        let mut line = format!(
            "Set up a remote named “{}” on the Remotes page: {} to {}",
            r.name,
            r.scheme.to_uppercase(),
            r.host
        );
        if let Some(port) = r.port {
            line.push_str(&format!(", port {port}"));
        }
        if let Some(user) = &r.user {
            line.push_str(&format!(", user {user}"));
        }
        line.push_str(&format!(", folder {}.", if r.path.is_empty() { "/" } else { &r.path }));
        if r.had_saved_password {
            line.push_str(" Its saved password was not imported; you will be asked for it.");
        }
        out.push(line);
    }
    out.extend(got.notes.iter().map(|n| format!("Check: {n}")));
    out
}

impl SyncPage {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let center = SharedSync::get(cx);
        let on_center = cx.observe(&center, |_, _, cx| cx.notify());
        Self {
            center,
            view: View::List,
            import_path: cx.new(|cx| {
                InputState::new(window, cx).placeholder("Path of a FreeFileSync .ffs_gui or .ffs_batch file")
            }),
            import_notes: vec![],
            message: None,
            _view_subscription: None,
            _subscriptions: vec![on_center],
        }
    }

    fn show_list(&mut self, cx: &mut Context<Self>) {
        self.view = View::List;
        self._view_subscription = None;
        self.center.update(cx, |c, cx| c.set_preview(None, cx));
        cx.notify();
    }

    /// Open the form. `old_name`: the saved job this replaces when saved.
    pub fn edit(&mut self, job: SyncJob, old_name: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let center = self.center.clone();
        let editor = cx.new(|cx| JobEditor::new(job, old_name, center, window, cx));
        self._view_subscription = Some(cx.subscribe(&editor, |this, _, event: &EditorEvent, cx| {
            if let EditorEvent::Saved(name) = event {
                this.message = Some((true, format!("Saved the job “{name}”.").into()));
            }
            this.show_list(cx);
        }));
        self.view = View::Editor(editor);
        self.message = None;
        cx.notify();
    }

    /// SYNC-6: compare the job's folders and show the plan.
    pub fn compare(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(job) = self.center.read(cx).jobs.find(name).cloned() else { return };
        let center = self.center.clone();
        // The job is not started by itself while its preview is open.
        center.update(cx, |c, cx| c.set_preview(Some(job.name.clone()), cx));
        let preview = cx.new(|cx| Preview::new(job, center, window, cx));
        self._view_subscription = Some(cx.subscribe(&preview, |this, _, event: &PreviewEvent, cx| match event {
            PreviewEvent::Close => this.show_list(cx),
        }));
        self.view = View::Preview(preview);
        self.message = None;
        cx.notify();
    }

    /// The preview on screen, if any.
    pub fn preview(&self) -> Option<Entity<Preview>> {
        match &self.view {
            View::Preview(p) => Some(p.clone()),
            _ => None,
        }
    }

    fn duplicate(&mut self, name: &str, cx: &mut Context<Self>) {
        self.message = Some(match self.center.update(cx, |c, cx| c.duplicate(name, cx)) {
            Ok(copy) => (true, format!("Made “{copy}”. It does not run by itself until you switch that on.").into()),
            Err(e) => (false, format!("The job could not be copied: {e}").into()),
        });
        cx.notify();
    }

    fn delete(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        let (this, name) = (cx.entity(), name.to_string());
        dialogs::confirm(
            format!("Delete the job “{name}”?"),
            "Only the saved job is removed. The folders and the files in them are not touched.",
            "Delete job",
            true,
            window,
            cx,
            move |_, cx| {
                this.update(cx, |this, cx| {
                    this.message = Some(match this.center.update(cx, |c, cx| c.delete_job(&name, cx)) {
                        Ok(()) => (true, format!("Deleted the job “{name}”. The folders were not touched.").into()),
                        Err(e) => (false, format!("The job could not be deleted: {e}").into()),
                    });
                    cx.notify();
                });
            },
        );
    }

    fn import(&mut self, cx: &mut Context<Self>) {
        let typed = self.import_path.read(cx).value().trim().trim_matches('"').to_string();
        self.import_notes.clear();
        if typed.is_empty() {
            self.message = Some((false, "Type the path of the FreeFileSync file to import.".into()));
            return cx.notify();
        }
        match self.center.update(cx, |c, cx| c.import_ffs(std::path::Path::new(&typed), cx)) {
            Ok(got) => {
                let names: Vec<String> = got.jobs.iter().map(|j| format!("“{}”", j.name)).collect();
                self.message = Some((
                    true,
                    format!(
                        "Imported {} from {typed}: {}. The original file was not changed.",
                        if names.len() == 1 { "1 job".to_string() } else { format!("{} jobs", names.len()) },
                        names.join(", ")
                    )
                    .into(),
                ));
                self.import_notes = import_lines(&got);
            }
            Err(e) => self.message = Some((false, format!("The file could not be imported: {e}. No job was added or changed. Check that it is a FreeFileSync .ffs_gui or .ffs_batch file.").into())),
        }
        cx.notify();
    }

    fn render_job(&self, job: &SyncJob, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let center = self.center.read(cx);
        let name = job.name.clone();
        let running = center.is_running(&name);
        let last = center.last_run(&name);
        let attention = center.attention(&name).map(str::to_string);
        let next = next_run_text(job, now_ms(), center.last_for_schedule(&name), utc_offset_secs(), running);
        let schedule = if job.automation.enabled && !job.automation.triggers.is_empty() {
            let all: Vec<String> = job.automation.triggers.iter().map(trigger_text).collect();
            format!("Runs {}. {next}", all.join(", and "))
        } else {
            next
        };
        let last_text = match last {
            Some(ms) => format!("Last complete run: {}", date(Some(ms))),
            None => "Last complete run: never".into(),
        };
        let theme = cx.theme();
        let (muted, border, warning) = (theme.muted_foreground, theme.border, theme.warning);
        let id = |what: &str| SharedString::from(format!("sync-{what}-{name}"));
        let button = |what: &str, label: &'static str| Button::new(id(what)).small().label(label);
        let for_click = name.clone();
        let act = move |f: fn(&mut Self, &str, &mut Window, &mut Context<Self>)| {
            let name = for_click.clone();
            move |this: &mut Self, _: &gpui_kit::ClickEvent, window: &mut Window, cx: &mut Context<Self>| {
                f(this, &name, window, cx)
            }
        };
        v_flex()
            .w_full()
            .min_w_0()
            .gap_1()
            .p_3()
            .border_b_1()
            .border_color(border)
            .child(
                // The name takes a line of its own before the buttons leave the window.
                h_flex()
                    .flex_wrap()
                    .gap_2()
                    .child(ui::text(id("job"), name.clone()).min_w_0().font_semibold())
                    .child(Tag::secondary().small().child(job.mode.label()))
                    .when(running, |this| this.child(Tag::success().small().child("Running")))
                    .when(attention.is_some(), |this| this.child(Tag::warning().small().child("Needs attention")))
                    .child(div().flex_1())
                    .child(
                        button("compare", "Compare")
                            .primary()
                            .disabled(running)
                            .on_click(cx.listener(act(|this, name, window, cx| this.compare(name, window, cx)))),
                    )
                    .child(button("edit", "Edit").on_click(cx.listener(act(|this, name, window, cx| {
                        if let Some(job) = this.center.read(cx).jobs.find(name).cloned() {
                            this.edit(job, Some(name.to_string()), window, cx);
                        }
                    }))))
                    .child(
                        button("duplicate", "Duplicate")
                            .on_click(cx.listener(act(|this, name, _, cx| this.duplicate(name, cx)))),
                    )
                    .child(
                        button("delete", "Delete")
                            .disabled(running)
                            .on_click(cx.listener(act(|this, name, window, cx| this.delete(name, window, cx)))),
                    ),
            )
            .child(ui::text(id("pairs"), pairs_text(job)).text_sm())
            .child(ui::text(id("times"), format!("{last_text}  ·  {schedule}")).text_sm().text_color(muted))
            .when_some(attention, |this, text| {
                this.child(
                    h_flex()
                        .gap_2()
                        .items_start()
                        .child(
                            ui::outcome(id("attention"), false, text).flex_1().min_w_0().text_sm().text_color(warning),
                        )
                        .child(button("dismiss", "Dismiss").ghost().on_click(cx.listener(act(|this, name, _, cx| {
                            this.center.update(cx, |c, cx| c.dismiss_attention(name, cx));
                        })))),
                )
            })
    }

    fn render_list(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let center = self.center.read(cx);
        let jobs = center.jobs.jobs.clone();
        let load_error = center.load_error.clone();
        let theme = cx.theme();
        let (muted, border, danger, success, warning) =
            (theme.muted_foreground, theme.border, theme.danger, theme.success, theme.warning);
        let rows: Vec<_> = jobs.iter().map(|job| self.render_job(job, cx).into_any_element()).collect();
        let header = v_flex()
            .gap_2()
            .p_3()
            .border_b_1()
            .border_color(border)
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("sync-new")
                            .primary()
                            .label("New sync job")
                            .on_click(cx.listener(|this, _, window, cx| this.edit(blank_job(), None, window, cx))),
                    )
                    .child(div().flex_1().min_w_0().child(Input::new(&self.import_path).id("ffs-path").aria_label("FreeFileSync file to import").small()))
                    .child(
                        Button::new("ffs-import")
                            .label("Import from FreeFileSync")
                            .on_click(cx.listener(|this, _, _, cx| this.import(cx))),
                    ),
            )
            .when_some(self.message.clone(), |this, (ok, text)| {
                this.child(ui::outcome("sync-message", ok, text).text_sm().text_color(if ok { success } else { danger }))
            })
            .children(self.import_notes.iter().enumerate().map(|(n, line)| {
                ui::outcome(SharedString::from(format!("ffs-note-{n}")), false, line.clone()).text_sm().text_color(warning)
            }))
            .when_some(load_error, |this, e| {
                this.child(
                    ui::outcome(
                        "sync-load-error",
                        false,
                        format!("The saved jobs could not be read, so none are shown: {e}. The file was left as it is; nothing runs until it can be read. Correct it and start Lumiere Sync again."),
                    )
                        .text_sm()
                        .text_color(danger),
                )
            });
        let body = if rows.is_empty() {
            ui::text(
                "sync-empty",
                "No sync jobs yet. A sync job keeps two folders in step: choose the folders and what may be copied or deleted, then compare before anything changes.",
            )
            .p_6()
            .text_sm()
            .text_color(muted)
            .into_any_element()
        } else {
            div()
                .flex_1()
                .min_h_0()
                .child(v_flex().id("sync-jobs").size_full().children(rows).overflow_y_scrollbar())
                .into_any_element()
        };
        v_flex().size_full().min_h_0().child(header).child(body)
    }
}

impl Render for SyncPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content = match &self.view {
            View::List => self.render_list(cx).into_any_element(),
            View::Editor(editor) => editor.clone().into_any_element(),
            View::Preview(preview) => preview.clone().into_any_element(),
        };
        div().id("sync-page").size_full().min_h_0().child(content)
    }
}
