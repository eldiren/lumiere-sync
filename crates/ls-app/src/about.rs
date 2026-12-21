//! The About dialog: what the app is, its licence and where its source is
//! (spec §2.2, §2.3). Nothing here contacts anything; the source link opens
//! in the browser only when its button is pressed.

use crate::keys::{self, DialogCancel};
use crate::ui;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::DialogId;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, StyledExt as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::{
    App, AppContext as _, Context, FocusHandle, InteractiveElement as _, IntoElement, ParentElement as _, Render,
    SharedString, Styled as _, Window, div, px,
};
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

pub const APP_NAME: &str = "Lumiere Sync";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const LICENCE_LINE: &str = "Free and open-source software under the GNU GPL version 3";
pub const SOURCE_URL: &str = "https://gitea.lolumi.com/eldiren/lumiere-sync";

/// How many lines of a text file the window draws.
const LINES_SHOWN: usize = 4000;
/// Larger files are not read into the window.
const MAX_TEXT_BYTES: u64 = 8 * 1024 * 1024;

type DialogSlot = Rc<Cell<Option<DialogId>>>;

fn close(slot: &DialogSlot, window: &mut Window, cx: &mut App) {
    if let Some(id) = slot.get() {
        window.close_dialog_by_id(id, cx);
    }
}

/// Where the packages put the text files, seen from the folder of the program:
/// beside it (Windows), in the bundle's Resources (macOS), in the documentation folder (Linux).
pub fn candidate_dirs(exe_dir: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![exe_dir.to_path_buf()];
    if let Some(up) = exe_dir.parent() {
        dirs.push(up.join("Resources"));
        dirs.push(up.join("share").join("doc").join("lumiere-sync"));
    }
    dirs
}

/// The first of `names` that exists as a file in one of the folders.
pub fn find_text(exe_dir: &Path, names: &[&str]) -> Option<PathBuf> {
    candidate_dirs(exe_dir).into_iter().flat_map(|d| names.iter().map(move |n| d.join(n))).find(|p| p.is_file())
}

fn exe_dir() -> Option<PathBuf> {
    std::env::current_exe().ok()?.parent().map(Path::to_path_buf)
}

pub fn licence_file() -> Option<PathBuf> {
    find_text(&exe_dir()?, &["LICENSE.txt", "LICENSE"])
}

pub fn notices_file() -> Option<PathBuf> {
    find_text(&exe_dir()?, &["THIRD-PARTY-NOTICES.txt"])
}

/// The lines of a text file for the window, and a note when not all of it is shown.
pub fn read_text(path: &Path) -> Result<(Vec<SharedString>, Option<String>), String> {
    let size = std::fs::metadata(path).map_err(|e| e.to_string())?.len();
    if size > MAX_TEXT_BYTES {
        return Err(format!(
            "The file is {} and is not shown here. Open it from {}.",
            crate::format::human(size),
            path.display()
        ));
    }
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&bytes);
    let all: Vec<&str> = text.lines().collect();
    let note = (all.len() > LINES_SHOWN)
        .then(|| format!("The first {LINES_SHOWN} of {} lines. The whole file is {}.", all.len(), path.display()));
    Ok((all.into_iter().take(LINES_SHOWN).map(|l| l.replace('\t', "    ").into()).collect(), note))
}

struct TextBody {
    lines: Vec<SharedString>,
    note: Option<String>,
    close_focus: FocusHandle,
    dialog: DialogSlot,
}

impl Render for TextBody {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (muted, border) = (theme.muted_foreground, theme.border);
        v_flex()
            .key_context(keys::DIALOG)
            .on_action(cx.listener(|this, _: &DialogCancel, window, cx| close(&this.dialog, window, cx)))
            .gap_3()
            .children(self.note.clone().map(|n| ui::text("about-text-note", n).text_xs().text_color(muted)))
            .child(
                div().h(px(420.)).border_1().border_color(border).p_2().child(
                    v_flex()
                        .id("about-text")
                        .size_full()
                        .text_xs()
                        .font_family("monospace")
                        .children(self.lines.iter().enumerate().map(|(n, line)| {
                            ui::text(SharedString::from(format!("about-text-line-{n}")), line.clone()).min_h(px(16.))
                        }))
                        .overflow_y_scrollbar(),
                ),
            )
            .child(
                h_flex().justify_end().child(
                    Button::new("about-text-close")
                        .primary()
                        .label("Close")
                        .track_focus(&self.close_focus)
                        .on_click(cx.listener(|this, _, window, cx| close(&this.dialog, window, cx))),
                ),
            )
    }
}

/// Show a text file that was shipped with the app.
pub fn open_text(title: &'static str, path: &Path, window: &mut Window, cx: &mut App) {
    let (lines, note) = match read_text(path) {
        Ok(read) => read,
        Err(e) => (vec![], Some(format!("The text could not be shown: {e}"))),
    };
    let dialog: DialogSlot = Rc::new(Cell::new(None));
    let close_focus = cx.focus_handle();
    let body = cx.new(|_| TextBody { lines, note, close_focus: close_focus.clone(), dialog: dialog.clone() });
    let first = Cell::new(true);
    let id = window.open_dialog(cx, move |d, window, cx| {
        if first.replace(false) {
            close_focus.focus(window, cx);
        }
        d.title(title).w(px(760.)).overlay_closable(true).keyboard(false).close_button(false).child(body.clone())
    });
    dialog.set(Some(id));
}

struct AboutBody {
    licence: Option<PathBuf>,
    notices: Option<PathBuf>,
    close_focus: FocusHandle,
    dialog: DialogSlot,
}

impl Render for AboutBody {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let (licence, notices) = (self.licence.clone(), self.notices.clone());
        v_flex()
            .key_context(keys::DIALOG)
            .on_action(cx.listener(|this, _: &DialogCancel, window, cx| close(&this.dialog, window, cx)))
            .gap_3()
            .child(ui::text("about-name", APP_NAME).text_lg().font_medium())
            .child(ui::text("about-version", format!("Version {VERSION}")).text_sm())
            .child(ui::text("about-licence", LICENCE_LINE).text_sm())
            .child(ui::text("about-source", format!("Source code: {SOURCE_URL}")).text_sm().text_color(muted))
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .children(licence.map(|path| {
                        Button::new("about-licence-text").small().label("Licence text").on_click(
                            move |_, window, cx| open_text("GNU General Public License, version 3", &path, window, cx),
                        )
                    }))
                    .children(notices.map(|path| {
                        Button::new("about-notices")
                            .small()
                            .label("Third-party notices")
                            .on_click(move |_, window, cx| open_text("Third-party notices", &path, window, cx))
                    }))
                    .child(
                        Button::new("about-open-source")
                            .small()
                            .label("Open the source page")
                            .tooltip("Opens the address above in your browser")
                            // Nothing is opened or contacted until this is pressed.
                            .on_click(|_, _, cx| cx.open_url(SOURCE_URL)),
                    ),
            )
            .child(
                h_flex().justify_end().child(
                    Button::new("about-close")
                        .primary()
                        .label("Close")
                        .track_focus(&self.close_focus)
                        .on_click(cx.listener(|this, _, window, cx| close(&this.dialog, window, cx))),
                ),
            )
    }
}

/// The About dialog, with the text files found beside this program.
pub fn open_about(window: &mut Window, cx: &mut App) {
    open_about_with(licence_file(), notices_file(), window, cx);
}

pub fn open_about_with(licence: Option<PathBuf>, notices: Option<PathBuf>, window: &mut Window, cx: &mut App) {
    let dialog: DialogSlot = Rc::new(Cell::new(None));
    let close_focus = cx.focus_handle();
    let body = cx.new(|_| AboutBody { licence, notices, close_focus: close_focus.clone(), dialog: dialog.clone() });
    let first = Cell::new(true);
    let id = window.open_dialog(cx, move |d, window, cx| {
        if first.replace(false) {
            close_focus.focus(window, cx);
        }
        d.title(format!("About {APP_NAME}"))
            .w(px(560.))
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
    fn the_text_files_are_found_where_each_package_puts_them() {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("app").join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        assert_eq!(find_text(&bin, &["LICENSE.txt", "LICENSE"]), None);
        // Linux package: ../share/doc/lumiere-sync
        let doc = root.path().join("app").join("share").join("doc").join("lumiere-sync");
        std::fs::create_dir_all(&doc).unwrap();
        std::fs::write(doc.join("LICENSE"), "GPL").unwrap();
        assert_eq!(find_text(&bin, &["LICENSE.txt", "LICENSE"]), Some(doc.join("LICENSE")));
        // macOS bundle: ../Resources
        let res = root.path().join("app").join("Resources");
        std::fs::create_dir_all(&res).unwrap();
        std::fs::write(res.join("THIRD-PARTY-NOTICES.txt"), "notices").unwrap();
        assert_eq!(find_text(&bin, &["THIRD-PARTY-NOTICES.txt"]), Some(res.join("THIRD-PARTY-NOTICES.txt")));
        // Windows: beside the program, which wins.
        std::fs::write(bin.join("LICENSE.txt"), "GPL").unwrap();
        assert_eq!(find_text(&bin, &["LICENSE.txt", "LICENSE"]), Some(bin.join("LICENSE.txt")));
        // A folder with that name is not the file.
        std::fs::create_dir(bin.join("THIRD-PARTY-NOTICES.txt")).unwrap();
        assert_eq!(find_text(&bin, &["THIRD-PARTY-NOTICES.txt"]), Some(res.join("THIRD-PARTY-NOTICES.txt")));
    }

    #[test]
    fn long_texts_are_cut_with_a_note() {
        let dir = tempfile::tempdir().unwrap();
        let short = dir.path().join("short.txt");
        std::fs::write(&short, "one\n\ttwo\n").unwrap();
        let (lines, note) = read_text(&short).unwrap();
        assert_eq!(lines, ["one", "    two"]);
        assert_eq!(note, None);
        let long = dir.path().join("long.txt");
        std::fs::write(&long, "x\n".repeat(LINES_SHOWN + 5)).unwrap();
        let (lines, note) = read_text(&long).unwrap();
        assert_eq!(lines.len(), LINES_SHOWN);
        assert!(note.unwrap().starts_with("The first 4000 of 4005 lines."));
        assert!(read_text(&dir.path().join("missing.txt")).is_err());
    }

    #[test]
    fn the_source_link_is_the_project_page() {
        assert_eq!(SOURCE_URL, "https://gitea.lolumi.com/eldiren/lumiere-sync");
        assert_eq!(LICENCE_LINE, "Free and open-source software under the GNU GPL version 3");
        assert!(!VERSION.is_empty());
    }
}
