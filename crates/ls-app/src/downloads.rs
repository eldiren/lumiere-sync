//! The Downloads page: add a link, and follow the downloads.

use crate::bridge::{Core, Shared};
use crate::queue::{JobFilter, JobList, SharedQueue};
use crate::ui;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{ActiveTheme as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AppContext as _, Context, Entity, InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    Styled as _, Subscription, Window, div,
};
use ls_engine::UrlSource;
use ls_ipc::Command;

/// A link that can be downloaded: http or https, with a host.
pub fn check_url(input: &str) -> Result<String, String> {
    let url = input.trim();
    if url.is_empty() {
        return Err("Paste or type a link first.".into());
    }
    let lower = url.to_ascii_lowercase();
    let rest = ["https://", "http://"].iter().find_map(|p| lower.starts_with(p).then(|| &url[p.len()..]));
    match rest {
        Some(rest) if rest.split(['/', '?', '#']).next().is_some_and(|host| !host.is_empty()) => {
            if url.chars().any(char::is_whitespace) {
                Err("A link cannot contain spaces. Paste one link at a time.".into())
            } else {
                Ok(url.to_string())
            }
        }
        Some(_) => Err("That link has no server name.".into()),
        None => Err("Only links that start with http:// or https:// can be downloaded.".into()),
    }
}

pub struct DownloadsPage {
    url: Entity<InputState>,
    dir: Entity<InputState>,
    list: Entity<JobList>,
    message: Option<(bool, SharedString)>,
    /// A link seen on the clipboard and not yet taken or dismissed (UI-10).
    offered: Option<String>,
    /// The last clipboard link looked at, so each link is offered once.
    seen: Option<String>,
    _subscriptions: Vec<Subscription>,
}

/// The link on the clipboard, if what is there is exactly one http(s) link.
pub fn clipboard_link(text: Option<String>) -> Option<String> {
    let text = text?;
    let mut lines = text.trim().lines();
    let first = lines.next()?.trim();
    if lines.next().is_some() {
        return None;
    }
    check_url(first).ok()
}

impl DownloadsPage {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let url = cx.new(|cx| InputState::new(window, cx).placeholder("https://example.com/file.zip"));
        let dir =
            cx.new(|cx| InputState::new(window, cx).placeholder("Save to the usual folder for this kind of file"));
        let on_enter = cx.subscribe_in(&url, window, |this, _, event: &InputEvent, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.add(window, cx);
            }
        });
        Self {
            url,
            dir,
            list: cx.new(|cx| JobList::new(JobFilter::Downloads, cx)),
            message: None,
            offered: None,
            // What was copied before the app started is not news.
            seen: clipboard_link(cx.read_from_clipboard().and_then(|item| item.text())),
            _subscriptions: vec![on_enter],
        }
    }

    /// The window came to the front: offer a link copied meanwhile. Nothing is
    /// started; the link only waits beside the Add field. True when a new link is offered.
    pub fn offer_from_clipboard(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(link) = clipboard_link(cx.read_from_clipboard().and_then(|item| item.text())) else { return false };
        if self.seen.as_ref() == Some(&link) || self.url.read(cx).value().trim() == link {
            return false;
        }
        self.seen = Some(link.clone());
        self.offered = Some(link);
        cx.notify();
        true
    }

    pub fn offered(&self) -> Option<&str> {
        self.offered.as_deref()
    }

    fn take_offer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(link) = self.offered.take() {
            self.url.update(cx, |input, cx| input.set_value(link, window, cx));
            self.message = None;
            cx.notify();
        }
    }

    fn paste(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match cx.read_from_clipboard().and_then(|item| item.text()) {
            Some(text) if !text.trim().is_empty() => {
                let first_line = text.trim().lines().next().unwrap_or_default().trim().to_string();
                self.url.update(cx, |input, cx| input.set_value(first_line, window, cx));
                self.message = None;
            }
            _ => self.message = Some((false, "The clipboard has no text to paste.".into())),
        }
        cx.notify();
    }

    fn add(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let url = match check_url(&self.url.read(cx).value()) {
            Ok(url) => url,
            Err(e) => {
                self.message = Some((false, e.into()));
                cx.notify();
                return;
            }
        };
        let dir = Some(self.dir.read(cx).value().trim().to_string()).filter(|d| !d.is_empty());
        let core = Core::get(cx).clone();
        let session = core.session.clone();
        let command = Command::AddDownload { url: Box::new(UrlSource { url, ..Default::default() }), dir };
        let queue = SharedQueue::get(cx);
        queue.update(cx, |q, _| q.state.expect_own_download());
        let added = core.spawn(async move { session.call(command).await });
        self.url.update(cx, |input, cx| input.set_value("", window, cx));
        self.message = Some((true, "Added. It starts as soon as a transfer slot is free.".into()));
        cx.spawn(async move |this, cx| {
            if let Ok(Err(e)) = added.await {
                queue.update(cx, |q, _| q.state.own_download_failed());
                let _ = this.update(cx, |this, cx| {
                    this.message = Some((false, format!("The download could not be added: {}. Nothing was downloaded. Check the link and try again.", e.message.trim_end_matches('.')).into()));
                    cx.notify();
                });
            }
        })
        .detach();
        cx.notify();
    }
}

impl Render for DownloadsPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let usual = Shared::get(cx).read(cx).settings.downloads.default_dir();
        let theme = cx.theme();
        v_flex()
            .id("downloads-page")
            .size_full()
            .min_h_0()
            .child(
                v_flex()
                    .gap_2()
                    .p_3()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        h_flex()
                            .gap_2()
                            .child(div().flex_1().min_w_0().child(
                                Input::new(&self.url).id("download-url").aria_label("Link to download").cleanable(true),
                            ))
                            .child(
                                Button::new("download-paste")
                                    .label("Paste")
                                    .tooltip("Put the link from the clipboard into the field")
                                    .on_click(cx.listener(|this, _, window, cx| this.paste(window, cx))),
                            )
                            .child(
                                Button::new("download-add")
                                    .primary()
                                    .label("Add download")
                                    .on_click(cx.listener(|this, _, window, cx| this.add(window, cx))),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(div().text_sm().text_color(theme.muted_foreground).child("Save to"))
                            .child(
                                div().flex_1().min_w_0().child(
                                    Input::new(&self.dir)
                                        .id("download-folder")
                                        .aria_label("Folder to save the download in")
                                        .small(),
                                ),
                            ),
                    )
                    .child(div().text_xs().text_color(theme.muted_foreground).child(format!(
                        "Leave “Save to” empty to use {} or the folder of the file's category (see Settings).",
                        usual.display()
                    )))
                    .when_some(self.offered.clone(), |this, link| {
                        this.child(
                            h_flex()
                                .gap_2()
                                .child(
                                    ui::text("clipboard-hint", format!("You copied a link: {link}"))
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_sm(),
                                )
                                .child(
                                    Button::new("clipboard-use")
                                        .small()
                                        .label("Put it in the field")
                                        .on_click(cx.listener(|this, _, window, cx| this.take_offer(window, cx))),
                                )
                                .child(Button::new("clipboard-dismiss").small().ghost().label("Ignore").on_click(
                                    cx.listener(|this, _, _, cx| {
                                        this.offered = None;
                                        cx.notify();
                                    }),
                                )),
                        )
                    })
                    .when_some(self.message.clone(), |this, (ok, text)| {
                        this.child(ui::outcome("download-message", ok, text).text_sm().text_color(if ok {
                            theme.success
                        } else {
                            theme.danger
                        }))
                    }),
            )
            .child(div().flex_1().min_h_0().child(self.list.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_single_link_on_the_clipboard_is_offered() {
        assert_eq!(
            clipboard_link(Some(" https://example.com/a.zip\n".into())),
            Some("https://example.com/a.zip".into())
        );
        assert_eq!(clipboard_link(Some("some copied text".into())), None);
        assert_eq!(clipboard_link(Some("https://a.example/x\nhttps://b.example/y".into())), None);
        assert_eq!(clipboard_link(Some("ftp://example.com/a".into())), None);
        assert_eq!(clipboard_link(None), None);
    }

    #[test]
    fn links_are_checked_before_they_are_queued() {
        assert_eq!(check_url("  https://example.com/a.zip \n"), Ok("https://example.com/a.zip".into()));
        assert_eq!(check_url("HTTP://Example.com"), Ok("HTTP://Example.com".into()));
        assert!(check_url("").unwrap_err().contains("Paste or type"));
        assert!(check_url("ftp://example.com/a").unwrap_err().contains("http:// or https://"));
        assert!(check_url("example.com/a.zip").unwrap_err().contains("http:// or https://"));
        assert!(check_url("https:///a.zip").unwrap_err().contains("no server name"));
        assert!(check_url("https://a.example/x https://b.example/y").unwrap_err().contains("one link at a time"));
    }
}
