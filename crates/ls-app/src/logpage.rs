//! The Log page, the "details" of one failure, and the list of keyboard
//! shortcuts (UI-16, UI-17).

use crate::keys::{self, CopyLog, DialogCancel, GoLog};
use crate::log::{self, Line};
use crate::ui;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::DialogId;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, StyledExt as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::{
    App, AppContext as _, ClipboardItem, Context, FocusHandle, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _, Task, Window, div, px,
};
use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

/// How many lines the page draws; the newest ones.
const SHOWN: usize = 400;

pub const WHAT_IS_REMOVED: &str = "Passwords, keys, tokens, cookies and the part of a link after “?” are removed before a line is kept, so this text is safe to copy into a message.";

pub struct LogPage {
    pub focus: FocusHandle,
    message: Option<SharedString>,
    _refresh: Task<()>,
}

impl LogPage {
    pub fn new(cx: &mut Context<Self>) -> Self {
        // New lines arrive from other threads; look for them twice a second.
        let refresh = cx.spawn(async move |this, cx| {
            let mut seen = log::recorded();
            loop {
                cx.background_executor().timer(Duration::from_millis(500)).await;
                let now = log::recorded();
                if now != seen {
                    seen = now;
                    if this.update(cx, |_, cx| cx.notify()).is_err() {
                        break;
                    }
                }
            }
        });
        Self { focus: cx.focus_handle().tab_stop(true), message: None, _refresh: refresh }
    }

    pub fn copy_all(&mut self, cx: &mut Context<Self>) {
        let lines = log::lines(log::CAPACITY);
        cx.write_to_clipboard(ClipboardItem::new_string(log::as_text(&lines)));
        self.message = Some(format!("Copied {}.", count(lines.len())).into());
        cx.notify();
    }

    fn clear(&mut self, cx: &mut Context<Self>) {
        log::clear();
        self.message = Some("The log was emptied.".into());
        cx.notify();
    }
}

fn count(n: usize) -> String {
    if n == 1 { "1 line".into() } else { format!("{n} lines") }
}

fn line_view(id: SharedString, line: &Line) -> impl IntoElement {
    // The level is a word in the line, not only a colour.
    ui::text(id, line.render()).text_xs().font_family("monospace").py_0p5()
}

impl Render for LogPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let has_keyboard = self.focus.is_focused(window);
        let all = log::lines(log::CAPACITY);
        let total = all.len();
        let shown = &all[total.saturating_sub(SHOWN)..];
        let theme = cx.theme();
        let (muted, border, ring) = (theme.muted_foreground, theme.border, theme.ring);
        let summary = if total == 0 {
            "Nothing has been logged in this session yet.".to_string()
        } else if total > shown.len() {
            format!("The newest {} of {} are shown. Copy all copies every line.", shown.len(), count(total))
        } else {
            format!("{} from this session, oldest first.", count(total))
        };
        let rows: Vec<_> = shown
            .iter()
            .enumerate()
            .map(|(n, line)| line_view(format!("log-line-{n}").into(), line).into_any_element())
            .collect();
        ui::region("log-page")
            .v_flex()
            .key_context(keys::LOG)
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &CopyLog, _, cx| this.copy_all(cx)))
            // UI-17: the page shows when it has the keyboard.
            .border_2()
            .border_color(if has_keyboard { ring } else { ring.alpha(0.) })
            .size_full()
            .min_h_0()
            .child(
                v_flex()
                    .gap_1()
                    .px_3()
                    .py_2()
                    .border_b_1()
                    .border_color(border)
                    .child(
                        h_flex()
                            .gap_2()
                            .child(ui::text("log-summary", summary).flex_1().text_sm())
                            .child(
                                Button::new("log-copy")
                                    .small()
                                    .label("Copy all")
                                    .on_click(cx.listener(|this, _, _, cx| this.copy_all(cx))),
                            )
                            .child(
                                Button::new("log-clear")
                                    .small()
                                    .label("Empty the log")
                                    .on_click(cx.listener(|this, _, _, cx| this.clear(cx))),
                            ),
                    )
                    .child(ui::text("log-help", WHAT_IS_REMOVED).text_xs().text_color(muted))
                    .children(self.message.clone().map(|m| ui::text("log-message", m).text_xs().text_color(muted))),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .child(v_flex().id("log-lines").size_full().px_3().py_2().children(rows).overflow_y_scrollbar()),
            )
    }
}

// ---------------------------------------------------------------------------
// Details of one failure
// ---------------------------------------------------------------------------

struct DetailsBody {
    intro: SharedString,
    lines: Vec<SharedString>,
    copied: bool,
    close_focus: FocusHandle,
    dialog: Rc<Cell<Option<DialogId>>>,
}

impl DetailsBody {
    fn close(&self, window: &mut Window, cx: &mut App) {
        if let Some(id) = self.dialog.get() {
            window.close_dialog_by_id(id, cx);
        }
    }
}

impl Render for DetailsBody {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let lines: Vec<_> = self
            .lines
            .iter()
            .enumerate()
            .map(|(n, line)| {
                ui::text(SharedString::from(format!("details-line-{n}")), line.clone())
                    .text_xs()
                    .font_family("monospace")
                    .py_0p5()
                    .into_any_element()
            })
            .collect();
        v_flex()
            .key_context(keys::DIALOG)
            .on_action(cx.listener(|this, _: &DialogCancel, window, cx| this.close(window, cx)))
            .gap_3()
            .child(ui::text("details-intro", self.intro.clone()).text_sm())
            .child(div().max_h(px(320.)).child(v_flex().id("details-lines").children(lines).overflow_y_scrollbar()))
            .child(ui::text("details-help", WHAT_IS_REMOVED).text_xs().text_color(muted))
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .children(self.copied.then(|| ui::text("details-copied", "Copied.").text_sm().text_color(muted)))
                    .child(Button::new("details-copy").label("Copy").on_click(cx.listener(|this, _, _, cx| {
                        let text = this.lines.iter().map(|l| l.to_string()).collect::<Vec<_>>().join("\n");
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                        this.copied = true;
                        cx.notify();
                    })))
                    .child(Button::new("details-open-log").label("Open the whole log").on_click(cx.listener(
                        |this, _, window, cx| {
                            this.close(window, cx);
                            window.dispatch_action(Box::new(GoLog), cx);
                        },
                    )))
                    .child(
                        Button::new("details-close")
                            .primary()
                            .label("Close")
                            .track_focus(&self.close_focus)
                            .on_click(cx.listener(|this, _, window, cx| this.close(window, cx))),
                    ),
            )
    }
}

/// Show raw lines behind a failure. Every line is redacted again here, whatever its source.
pub fn open_details(
    title: impl Into<SharedString>,
    intro: impl Into<SharedString>,
    lines: Vec<String>,
    window: &mut Window,
    cx: &mut App,
) {
    let title = title.into();
    let dialog = Rc::new(Cell::new(None));
    let close_focus = cx.focus_handle();
    let lines: Vec<SharedString> = lines.iter().map(|l| log::redact(l).into()).collect();
    let body = cx.new(|_| DetailsBody {
        intro: intro.into(),
        lines,
        copied: false,
        close_focus: close_focus.clone(),
        dialog: dialog.clone(),
    });
    let first = Cell::new(true);
    let id = window.open_dialog(cx, move |d, window, cx| {
        if first.replace(false) {
            close_focus.focus(window, cx);
        }
        d.title(title.clone()).overlay_closable(true).keyboard(true).child(body.clone())
    });
    dialog.set(Some(id));
}

// ---------------------------------------------------------------------------
// Keyboard shortcuts
// ---------------------------------------------------------------------------

/// The list of shortcuts, drawn from the table the bindings are registered from.
pub fn shortcut_list(cx: &App) -> impl IntoElement + use<> {
    let muted = cx.theme().muted_foreground;
    let mut out = v_flex().gap_1();
    let mut group = "";
    for (n, (g, keys, what)) in keys::listing().into_iter().enumerate() {
        if g != group {
            group = g;
            out = out.child(div().pt_2().text_sm().font_semibold().child(g));
        }
        out = out.child(
            h_flex()
                .gap_3()
                .items_start()
                .text_sm()
                .child(
                    ui::text(SharedString::from(format!("shortcut-{n}-keys")), keys)
                        .w(px(190.))
                        .flex_shrink_0()
                        .font_medium(),
                )
                .child(ui::text(SharedString::from(format!("shortcut-{n}-what")), what).text_color(muted)),
        );
    }
    out
}

/// F1: the list in a dialog. Escape or Enter closes it.
pub fn open_shortcuts(window: &mut Window, cx: &mut App) {
    window.open_dialog(cx, move |d, _, cx| {
        d.title("Keyboard shortcuts").overlay_closable(true).keyboard(true).child(
            div().max_h(px(460.)).child(v_flex().id("shortcuts-list").child(shortcut_list(cx)).overflow_y_scrollbar()),
        )
    });
}

// ---------------------------------------------------------------------------
// A short list of facts (properties of a file, a share link)
// ---------------------------------------------------------------------------

struct FactsBody {
    note: Option<SharedString>,
    facts: Vec<(SharedString, SharedString)>,
    /// What "Copy" puts on the clipboard, and what the button is called.
    copy: Option<(SharedString, SharedString)>,
    copied: bool,
    close_focus: FocusHandle,
    dialog: Rc<Cell<Option<DialogId>>>,
}

impl Render for FactsBody {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let mut list = v_flex().gap_1();
        for (n, (name, value)) in self.facts.iter().enumerate() {
            list = list.child(
                h_flex()
                    .gap_3()
                    .items_start()
                    .text_sm()
                    .child(div().w(px(120.)).flex_shrink_0().text_color(muted).child(name.clone()))
                    .child(
                        ui::text(SharedString::from(format!("fact-{n}")), value.clone())
                            .aria_label(format!("{name}: {value}"))
                            .min_w_0(),
                    ),
            );
        }
        let close = |this: &Self, window: &mut Window, cx: &mut App| {
            if let Some(id) = this.dialog.get() {
                window.close_dialog_by_id(id, cx);
            }
        };
        v_flex()
            .key_context(keys::DIALOG)
            .on_action(cx.listener(move |this, _: &DialogCancel, window, cx| close(this, window, cx)))
            .gap_3()
            .children(self.note.clone().map(|n| ui::text("facts-note", n).text_sm()))
            .child(list)
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .children(self.copied.then(|| ui::text("facts-copied", "Copied.").text_sm().text_color(muted)))
                    .children(self.copy.clone().map(|(text, label)| {
                        Button::new("facts-copy").label(label).on_click(cx.listener(move |this, _, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(text.to_string()));
                            this.copied = true;
                            cx.notify();
                        }))
                    }))
                    .child(
                        Button::new("facts-close")
                            .primary()
                            .label("Close")
                            .track_focus(&self.close_focus)
                            .on_click(cx.listener(move |this, _, window, cx| close(this, window, cx))),
                    ),
            )
    }
}

/// Show named values with a Close button (and Copy, when `copy` gives the text and the button's name).
pub fn open_facts(
    title: impl Into<SharedString>,
    note: Option<String>,
    facts: Vec<(String, String)>,
    copy: Option<(String, &'static str)>,
    window: &mut Window,
    cx: &mut App,
) {
    let title = title.into();
    let dialog = Rc::new(Cell::new(None));
    let close_focus = cx.focus_handle();
    let body = cx.new(|_| FactsBody {
        note: note.map(Into::into),
        facts: facts.into_iter().map(|(n, v)| (n.into(), v.into())).collect(),
        copy: copy.map(|(text, label)| (text.into(), label.into())),
        copied: false,
        close_focus: close_focus.clone(),
        dialog: dialog.clone(),
    });
    let first = Cell::new(true);
    let id = window.open_dialog(cx, move |d, window, cx| {
        if first.replace(false) {
            close_focus.focus(window, cx);
        }
        d.title(title.clone()).overlay_closable(true).keyboard(true).child(body.clone())
    });
    dialog.set(Some(id));
}
