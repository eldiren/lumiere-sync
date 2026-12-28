//! Dialogs: questions from running jobs, prompts from connections, and
//! small text prompts used by the pages.

use crate::bridge::{Core, PromptRequest};
use crate::format::{date, human};
use crate::keys::{self, DialogCancel};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::dialog::DialogId;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{ActiveTheme as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Context, Entity, FocusHandle, Global, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, Styled as _, Subscription, Window, div,
};
use ls_engine::{Answer, Choice, Question, QuestionKind};
use ls_ipc::Command;
use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;

// ---------------------------------------------------------------------------
// Questions from jobs (UI-9, REN-4, REN-8, REN-10)
// ---------------------------------------------------------------------------

pub fn question_title(kind: &QuestionKind) -> String {
    match kind {
        QuestionKind::Conflict { dst_location, .. } => format!("“{}” already exists", dst_location.name()),
        QuestionKind::ConfirmEmulated { .. } => "This move takes several steps".into(),
        QuestionKind::DeleteBlocked { path } => format!("“{}” cannot be removed from its old place", path.name()),
        QuestionKind::InterruptedMove { .. } => "A move was interrupted".into(),
        QuestionKind::Confirm { title, .. } => title.clone(),
    }
}

/// The explanation, one paragraph per entry.
pub fn question_text(kind: &QuestionKind) -> Vec<String> {
    match kind {
        QuestionKind::Conflict { src, dst, dst_location } => vec![
            format!("{dst_location} is already there."),
            format!("Existing file: {}, changed {}", human(dst.size), date_or_unknown(dst.mtime_ms)),
            format!("New file: {}, changed {}", human(src.size), date_or_unknown(src.mtime_ms)),
        ],
        QuestionKind::ConfirmEmulated { objects, bytes, method, transfers_data } => {
            let mut v = vec![format!(
                "This storage has no folder rename of its own, so the move is done as: {} for {objects} objects ({}).",
                method.describe(),
                human(*bytes)
            )];
            if *transfers_data {
                v.push("All data passes through this computer.".into());
            }
            v.push(
                "Until it finishes, some objects are at the old name and some at the new one. If it is interrupted, you can resume it or roll it back."
                    .into(),
            );
            v
        }
        QuestionKind::DeleteBlocked { path } => vec![
            format!("{path} is protected by a retention lock, so it cannot be deleted after it has been copied."),
            "You can copy it instead of moving it. The original stays where it is.".into(),
        ],
        QuestionKind::InterruptedMove { done, total } => vec![
            format!("The move stopped after {done} of {total} items."),
            "Resume finishes it. Roll back returns the moved items to where they were. Leaving it keeps both places as they are now."
                .into(),
        ],
        QuestionKind::Confirm { detail, .. } => vec![detail.clone()],
    }
}

fn date_or_unknown(ms: Option<i64>) -> String {
    let d = date(ms);
    if d.is_empty() { "at an unknown time".into() } else { d }
}

pub fn choice_label(choice: Choice, kind: &QuestionKind) -> &'static str {
    match choice {
        Choice::Overwrite => "Replace",
        Choice::OverwriteIfNewer => "Replace if newer",
        Choice::OverwriteIfSizeDiffers => "Replace if the size differs",
        Choice::Skip => "Skip",
        Choice::Rename => "Keep both",
        Choice::Resume => "Continue the partial file",
        Choice::Continue => "Continue",
        Choice::Cancel => match kind {
            QuestionKind::InterruptedMove { .. } => "Leave it as it is",
            QuestionKind::Conflict { .. } => "Stop this job",
            _ => "Cancel",
        },
        Choice::CopyInstead => "Copy instead of moving",
        Choice::ResumeMove => "Resume the move",
        Choice::RollBack => "Roll back",
    }
}

/// Which question dialogs are on screen, so each is shown once and closed
/// when its question is answered elsewhere (for example from the command line).
#[derive(Default)]
struct OpenQuestions(HashMap<u64, (DialogId, FocusHandle)>);

impl Global for OpenQuestions {}

struct QuestionBody {
    question: Question,
    apply_to_all: bool,
    /// The keyboard starts on the safe answer.
    safe_focus: FocusHandle,
}

/// UI-17: the answer Enter gives when a question opens. It never replaces,
/// deletes or rolls anything back: Skip, else the answer that stops, else the
/// first answer that changes nothing that exists.
pub fn safe_choice(choices: &[Choice]) -> usize {
    let destructive = |c: &Choice| {
        matches!(c, Choice::Overwrite | Choice::OverwriteIfNewer | Choice::OverwriteIfSizeDiffers | Choice::RollBack)
    };
    choices
        .iter()
        .position(|c| *c == Choice::Skip)
        .or_else(|| choices.iter().position(|c| *c == Choice::Cancel))
        .or_else(|| choices.iter().position(|c| !destructive(c)))
        .unwrap_or(0)
}

impl QuestionBody {
    fn answer(&mut self, choice: Choice, window: &mut Window, cx: &mut Context<Self>) {
        let answer = Answer { choice, apply_to_all: self.apply_to_all && self.question.can_apply_to_all };
        let id = self.question.id;
        let core = Core::get(cx).clone();
        let session = core.session.clone();
        core.spawn(async move {
            let _ = session.call(Command::Answer { question: id, answer }).await;
        });
        close_question(id, window, cx);
    }
}

impl Render for QuestionBody {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let kind = self.question.kind.clone();
        let mut buttons = h_flex().flex_wrap().gap_2().justify_end();
        let safe = safe_choice(&self.question.choices);
        for (ix, choice) in self.question.choices.iter().copied().enumerate() {
            let label = choice_label(choice, &kind);
            let mut b = Button::new(SharedString::from(format!("answer-{ix}"))).label(label);
            if ix == safe {
                b = b.primary().track_focus(&self.safe_focus);
            }
            buttons =
                buttons.child(b.on_click(cx.listener(move |this, _, window, cx| this.answer(choice, window, cx))));
        }
        let id = self.question.id;
        v_flex()
            .key_context(keys::DIALOG)
            // Escape puts the dialog away without answering: the job keeps waiting,
            // and the Queue page offers the question again.
            .on_action(cx.listener(move |_, _: &DialogCancel, window, cx| close_question(id, window, cx)))
            .gap_3()
            .children(question_text(&kind).into_iter().map(|p| div().text_sm().child(p)))
            .when(self.question.can_apply_to_all, |this| {
                this.child(
                    Checkbox::new("apply-to-all")
                        .label("Do the same for the rest of this job")
                        .checked(self.apply_to_all)
                        .on_change(cx.listener(|this, next: &bool, _, cx| {
                            this.apply_to_all = *next;
                            cx.notify();
                        })),
                )
            })
            .child(buttons)
    }
}

/// Show the dialog for a question unless it is already on screen.
pub fn open_question(question: &Question, window: &mut Window, cx: &mut App) {
    if cx.default_global::<OpenQuestions>().0.contains_key(&question.id) {
        return;
    }
    let title = SharedString::from(question_title(&question.kind));
    let safe_focus = cx.focus_handle();
    let focus = safe_focus.clone();
    let body =
        cx.new(|_| QuestionBody { question: question.clone(), apply_to_all: false, safe_focus: safe_focus.clone() });
    let first = Cell::new(true);
    let id = window.open_dialog(cx, move |dialog, window, cx| {
        if first.replace(false) {
            safe_focus.focus(window, cx);
        }
        dialog.title(title.clone()).overlay_closable(false).keyboard(false).close_button(false).child(body.clone())
    });
    cx.default_global::<OpenQuestions>().0.insert(question.id, (id, focus));
}

/// Take a question's dialog off the screen (answered here or elsewhere).
pub fn close_question(question_id: u64, window: &mut Window, cx: &mut App) {
    if let Some((dialog, _)) = cx.default_global::<OpenQuestions>().0.remove(&question_id) {
        window.close_dialog_by_id(dialog, cx);
        // UI-17: when several questions are open, the keyboard goes to the next one
        // (the newest), so Escape and the answers keep working without a pointer.
        let next =
            cx.default_global::<OpenQuestions>().0.iter().max_by_key(|(id, _)| **id).map(|(_, (_, f))| f.clone());
        if let Some(next) = next {
            window.defer(cx, move |window, cx| next.focus(window, cx));
        }
    }
}

// ---------------------------------------------------------------------------
// A one-field prompt
// ---------------------------------------------------------------------------

pub struct TextPrompt {
    pub title: SharedString,
    /// Shown above the field.
    pub description: Option<SharedString>,
    pub placeholder: SharedString,
    pub initial: String,
    /// Hide what is typed (passwords).
    pub masked: bool,
    pub ok_label: SharedString,
}

impl TextPrompt {
    pub fn new(title: impl Into<SharedString>, ok_label: impl Into<SharedString>) -> Self {
        Self {
            title: title.into(),
            description: None,
            placeholder: "".into(),
            initial: String::new(),
            masked: false,
            ok_label: ok_label.into(),
        }
    }
    pub fn description(mut self, text: impl Into<SharedString>) -> Self {
        self.description = Some(text.into());
        self
    }
    pub fn placeholder(mut self, text: impl Into<SharedString>) -> Self {
        self.placeholder = text.into();
        self
    }
    pub fn initial(mut self, text: impl Into<String>) -> Self {
        self.initial = text.into();
        self
    }
    pub fn masked(mut self, masked: bool) -> Self {
        self.masked = masked;
        self
    }
}

type Submit = Rc<dyn Fn(String, &mut Window, &mut App) -> Result<(), String>>;
type Dismiss = Rc<dyn Fn(&mut Window, &mut App)>;

struct PromptBody {
    title: SharedString,
    input: Entity<InputState>,
    description: Option<SharedString>,
    ok_label: SharedString,
    error: Option<SharedString>,
    on_submit: Submit,
    on_cancel: Dismiss,
    dialog: Rc<Cell<Option<DialogId>>>,
    _subscriptions: Vec<Subscription>,
}

impl PromptBody {
    fn close(&self, window: &mut Window, cx: &mut App) {
        if let Some(id) = self.dialog.get() {
            window.close_dialog_by_id(id, cx);
        }
    }
    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let value = self.input.read(cx).value().to_string();
        match (self.on_submit)(value, window, cx) {
            Ok(()) => self.close(window, cx),
            Err(e) => {
                self.error = Some(e.into());
                cx.notify();
            }
        }
    }
    fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        (self.on_cancel)(window, cx);
        self.close(window, cx);
    }
}

impl Render for PromptBody {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let name = self.description.clone().unwrap_or_else(|| self.title.clone());
        v_flex()
            .key_context(keys::DIALOG)
            .on_action(cx.listener(|this, _: &DialogCancel, window, cx| this.cancel(window, cx)))
            .gap_3()
            .when_some(self.description.clone(), |this, d| this.child(div().text_sm().child(d)))
            .child(Input::new(&self.input).id("prompt-input").aria_label(name))
            .when_some(self.error.clone(), |this, e| {
                // UI-17: an error is marked with a word, not only with colour.
                this.child(
                    crate::ui::text("prompt-error", format!("Not accepted: {e}"))
                        .text_sm()
                        .text_color(cx.theme().danger),
                )
            })
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("prompt-cancel")
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, window, cx| this.cancel(window, cx))),
                    )
                    .child(
                        Button::new("prompt-ok")
                            .primary()
                            .label(self.ok_label.clone())
                            .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
                    ),
            )
    }
}

/// Ask for one line of text. `on_submit` returns an error to keep the dialog
/// open and show what is wrong; `on_cancel` runs when the person backs out.
pub fn open_text_prompt(
    prompt: TextPrompt,
    window: &mut Window,
    cx: &mut App,
    on_submit: impl Fn(String, &mut Window, &mut App) -> Result<(), String> + 'static,
    on_cancel: impl Fn(&mut Window, &mut App) + 'static,
) {
    let TextPrompt { title, description, placeholder, initial, masked, ok_label } = prompt;
    let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder).default_value(initial).masked(masked));
    let dialog = Rc::new(Cell::new(None));
    let body = cx.new(|cx| {
        let enter = cx.subscribe_in(&input, window, |this: &mut PromptBody, _, event: &InputEvent, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.submit(window, cx);
            }
        });
        PromptBody {
            title: title.clone(),
            input: input.clone(),
            description,
            ok_label,
            error: None,
            on_submit: Rc::new(on_submit),
            on_cancel: Rc::new(on_cancel),
            dialog: dialog.clone(),
            _subscriptions: vec![enter],
        }
    });
    let first = Cell::new(true);
    let id = window.open_dialog(cx, move |d, window, cx| {
        if first.replace(false) {
            input.update(cx, |state, cx| state.focus(window, cx));
        }
        // Every way out goes through the two buttons, so `on_cancel` always runs.
        d.title(title.clone()).overlay_closable(false).keyboard(false).close_button(false).child(body.clone())
    });
    dialog.set(Some(id));
}

struct ConfirmBody {
    description: SharedString,
    ok_label: SharedString,
    danger: bool,
    on_ok: Dismiss,
    on_cancel: Dismiss,
    cancel_focus: FocusHandle,
    ok_focus: FocusHandle,
    dialog: Rc<Cell<Option<DialogId>>>,
}

impl ConfirmBody {
    fn close(&self, window: &mut Window, cx: &mut App) {
        if let Some(id) = self.dialog.get() {
            window.close_dialog_by_id(id, cx);
        }
    }
}

impl ConfirmBody {
    fn cancel(&self, window: &mut Window, cx: &mut App) {
        self.close(window, cx);
        (self.on_cancel)(window, cx);
    }
}

impl Render for ConfirmBody {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut ok = Button::new("ok").label(self.ok_label.clone()).track_focus(&self.ok_focus);
        ok = if self.danger { ok.danger() } else { ok.primary() };
        v_flex()
            .key_context(keys::DIALOG)
            .on_action(cx.listener(|this, _: &DialogCancel, window, cx| this.cancel(window, cx)))
            .gap_3()
            .child(crate::ui::text("confirm-text", self.description.clone()).text_sm())
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("cancel")
                            .label("Cancel")
                            .track_focus(&self.cancel_focus)
                            .on_click(cx.listener(|this, _, window, cx| this.cancel(window, cx))),
                    )
                    .child(ok.on_click(cx.listener(|this, _, window, cx| {
                        this.close(window, cx);
                        (this.on_ok)(window, cx);
                    }))),
            )
    }
}

/// Ask before doing something. UI-17: Escape cancels. Enter presses the button
/// the keyboard is on, and that is Cancel when the action cannot be taken back
/// (`danger`), so a destructive action is never the default.
pub fn confirm(
    title: impl Into<SharedString>,
    description: impl Into<SharedString>,
    ok_label: impl Into<SharedString>,
    danger: bool,
    window: &mut Window,
    cx: &mut App,
    on_ok: impl Fn(&mut Window, &mut App) + 'static,
) {
    let question = Confirm { title: title.into(), description: description.into(), ok_label: ok_label.into(), danger };
    confirm_or(question, window, cx, on_ok, |_, _| {});
}

/// What [`confirm_or`] asks.
pub struct Confirm {
    pub title: SharedString,
    pub description: SharedString,
    pub ok_label: SharedString,
    /// The action cannot be taken back: the keyboard starts on Cancel.
    pub danger: bool,
}

/// Like [`confirm`], for a question where Cancel (or Escape) does something too.
pub fn confirm_or(
    question: Confirm,
    window: &mut Window,
    cx: &mut App,
    on_ok: impl Fn(&mut Window, &mut App) + 'static,
    on_cancel: impl Fn(&mut Window, &mut App) + 'static,
) {
    let Confirm { title, description, ok_label, danger } = question;
    let dialog = Rc::new(Cell::new(None));
    let (cancel_focus, ok_focus) = (cx.focus_handle(), cx.focus_handle());
    let first_focus = if danger { cancel_focus.clone() } else { ok_focus.clone() };
    let body = cx.new(|_| ConfirmBody {
        description,
        ok_label,
        danger,
        on_ok: Rc::new(on_ok),
        on_cancel: Rc::new(on_cancel),
        cancel_focus,
        ok_focus,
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

// ---------------------------------------------------------------------------
// Prompts from connections (BE-2 host keys, passwords, one-time codes)
// ---------------------------------------------------------------------------

pub fn trust_host_text(host: &str, key_type: &str, fingerprint: &str) -> Vec<String> {
    vec![
        format!("The server {host} is not known yet."),
        format!("{key_type} key fingerprint: {fingerprint}"),
        "Compare it with the fingerprint from the server's administrator. If it matches, trusting it is safe; if it does not, someone may be intercepting the connection."
            .into(),
    ]
}

/// Show the dialog for a request from a connecting backend and send the
/// answer back to the Tokio thread that is waiting for it.
pub fn open_prompt(request: PromptRequest, window: &mut Window, cx: &mut App) {
    match request {
        PromptRequest::TrustHost { host, key_type, fingerprint, reply } => {
            let lines: Vec<SharedString> =
                trust_host_text(&host, &key_type, &fingerprint).into_iter().map(Into::into).collect();
            let dialog: Rc<Cell<Option<DialogId>>> = Rc::new(Cell::new(None));
            let d2 = dialog.clone();
            // The keyboard starts on the answer that connects to nothing.
            let no_focus = cx.focus_handle();
            let first = Cell::new(true);
            let id = window.open_dialog(cx, move |d, window, cx| {
                if first.replace(false) {
                    no_focus.focus(window, cx);
                }
                let (escape_reply, escape_dialog) = (reply.clone(), d2.clone());
                let answer = |trusted: bool| {
                    let (reply, dialog) = (reply.clone(), d2.clone());
                    move |_: &gpui_kit::ClickEvent, window: &mut Window, cx: &mut App| {
                        let _ = reply.send(trusted);
                        if let Some(id) = dialog.get() {
                            window.close_dialog_by_id(id, cx);
                        }
                    }
                };
                d.title("Trust this server?").overlay_closable(false).keyboard(false).close_button(false).child(
                    v_flex()
                        .key_context(keys::DIALOG)
                        .on_action(move |_: &DialogCancel, window, cx| {
                            let _ = escape_reply.send(false);
                            if let Some(id) = escape_dialog.get() {
                                window.close_dialog_by_id(id, cx);
                            }
                        })
                        .gap_3()
                        .children(lines.iter().cloned().map(|l| div().text_sm().child(l)))
                        .child(
                            h_flex()
                                .gap_2()
                                .justify_end()
                                .child(
                                    Button::new("trust-no")
                                        .label("Do not connect")
                                        .track_focus(&no_focus)
                                        .on_click(answer(false)),
                                )
                                .child(
                                    Button::new("trust-yes")
                                        .primary()
                                        .label("Trust and remember")
                                        .on_click(answer(true)),
                                ),
                        ),
                )
            });
            dialog.set(Some(id));
        }
        PromptRequest::Ask { prompt, echo, reply } => {
            let cancel = reply.clone();
            open_text_prompt(
                TextPrompt::new("Sign-in needs an answer", "Continue").description(prompt).masked(!echo),
                window,
                cx,
                move |value, _, _| {
                    let _ = reply.send(Some(value));
                    Ok(())
                },
                move |_, _| {
                    let _ = cancel.send(None);
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ls_engine::Location;
    use ls_vfs::{Entry, VPath, ops::MoveMethod};

    #[test]
    fn conflict_question_says_what_is_there_and_what_is_new() {
        let at = Location::new("media", VPath::parse("masters/reel.mov").unwrap());
        let kind = QuestionKind::Conflict {
            src: Box::new(Entry::file(VPath::parse("reel.mov").unwrap(), 2048)),
            dst: Box::new(Entry::file(at.path.clone(), 1024).with_mtime(Some(0))),
            dst_location: at,
        };
        assert_eq!(question_title(&kind), "“reel.mov” already exists");
        let text = question_text(&kind).join("\n");
        assert!(text.contains("media:masters/reel.mov"), "{text}");
        assert!(text.contains("Existing file: 1.0 KiB"), "{text}");
        assert!(text.contains("New file: 2.0 KiB, changed at an unknown time"), "{text}");
        assert_eq!(choice_label(Choice::Rename, &kind), "Keep both");
        assert_eq!(choice_label(Choice::Cancel, &kind), "Stop this job");
    }

    #[test]
    fn emulated_move_names_the_method() {
        let kind = QuestionKind::ConfirmEmulated {
            objects: 1200,
            bytes: 5 << 30,
            method: MoveMethod::TransferDelete,
            transfers_data: true,
        };
        let text = question_text(&kind).join("\n");
        assert!(text.contains("transfer, verify, delete for 1200 objects (5.0 GiB)"), "{text}");
        assert!(text.contains("All data passes through this computer."), "{text}");
        let interrupted = QuestionKind::InterruptedMove { done: 3, total: 9 };
        assert!(question_text(&interrupted)[0].contains("3 of 9"));
        assert_eq!(choice_label(Choice::Cancel, &interrupted), "Leave it as it is");
    }

    #[test]
    fn the_answer_that_starts_with_the_keyboard_never_destroys_anything() {
        use Choice::*;
        // A conflict: Skip, although Replace is listed first.
        assert_eq!(safe_choice(&[Overwrite, OverwriteIfNewer, Skip, Rename, Cancel]), 2);
        // No Skip: the answer that stops.
        assert_eq!(safe_choice(&[Continue, Cancel]), 1);
        assert_eq!(safe_choice(&[ResumeMove, RollBack, Cancel]), 2);
        // Neither: the first answer that replaces or undoes nothing.
        assert_eq!(safe_choice(&[Overwrite, Rename]), 1);
        assert_eq!(safe_choice(&[RollBack, ResumeMove]), 1);
        // Only destructive answers exist: the first, and the dialog still needs a deliberate Enter.
        assert_eq!(safe_choice(&[Overwrite]), 0);
        for choices in [vec![Overwrite, Skip], vec![RollBack, Cancel], vec![OverwriteIfSizeDiffers, CopyInstead]] {
            let safe = choices[safe_choice(&choices)];
            assert!(!matches!(safe, Overwrite | OverwriteIfNewer | OverwriteIfSizeDiffers | RollBack), "{choices:?}");
        }
    }

    #[test]
    fn host_key_text_shows_type_and_fingerprint() {
        let t = trust_host_text("files.example", "ssh-ed25519", "SHA256:abc").join("\n");
        assert!(t.contains("files.example") && t.contains("ssh-ed25519 key fingerprint: SHA256:abc"), "{t}");
    }
}
