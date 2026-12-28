//! UI-17: whole flows driven from the keyboard only, and a walk over every
//! page that fails on an interactive element without an accessible name.
//!
//! The flow tests in this file never click: they press keys and type, the way
//! someone without a pointer would. Files are prepared on disk beforehand.

use crate::files::table::Side;
use crate::queue::SharedQueue;
use crate::shell::Page;
use crate::ui_tests::TestApp;
use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{Role, TestAppContext};
use ls_engine::{Choice, JobState};
use ls_sync::{Jobs, Mode};

/// The key held for shortcuts: Command on a Mac, Ctrl elsewhere.
const MODIFIER: &str = if cfg!(target_os = "macos") { "cmd" } else { "ctrl" };

fn key(rest: &str) -> String {
    format!("{MODIFIER}-{rest}")
}

fn page(app: &TestApp, cx: &mut TestAppContext) -> Page {
    app.shell.read_with(cx, |shell, _| shell.page())
}

fn jobs_in_queue(cx: &mut TestAppContext) -> usize {
    let queue = cx.update(|cx| SharedQueue::get(cx));
    queue.read_with(cx, |q, _| q.state.jobs().count())
}

fn pane_names(app: &TestApp, cx: &mut TestAppContext, side: Side) -> Vec<String> {
    app.shell.read_with(cx, |shell, cx| shell.files.read(cx).pane(side).read(cx).names(cx))
}

/// Show a folder in the file list that has the keyboard: Ctrl+L, type, Enter.
fn type_folder(app: &TestApp, cx: &mut TestAppContext, side: Side, folder: &std::path::Path, expect: &[&str]) {
    app.press(cx, &key("l"));
    app.press(cx, &key("a"));
    app.type_text(cx, &folder.display().to_string());
    app.press(cx, "enter");
    for _ in 0..1500 {
        cx.run_until_parked();
        let listed = app.with(cx, |_, cx| {
            let pane = app.shell.read(cx).files.read(cx).pane(side).read(cx);
            !pane.is_loading() && pane.names(cx) == expect
        });
        if listed {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let state = app.with(cx, |window, cx| {
        let pane = app.shell.read(cx).files.read(cx).pane(side).read(cx);
        let typed = window.find(format!("{}-path", side.id())).value().map(|v| v.to_string());
        format!(
            "typed {typed:?}, loading {}, {} names, error {:?}, problem {:?}",
            pane.is_loading(),
            pane.names(cx).len(),
            pane.error(),
            window.try_find("path-problem").and_then(|e| e.label().map(|l| l.to_string()))
        )
    });
    panic!("the typed folder was not listed: {state}");
}

fn list_has_keyboard(app: &TestApp, cx: &mut TestAppContext, side: Side) -> bool {
    app.with(cx, |window, cx| app.shell.read(cx).files.read(cx).pane(side).read(cx).list_has_focus(window, cx))
}

#[gpui_kit::test]
async fn files_are_copied_a_conflict_answered_and_the_job_removed_by_keyboard_only(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    let (src, dst) = (app.folder("new"), app.folder("old"));
    std::fs::write(src.join("cut.txt"), b"the new version").unwrap();
    std::fs::write(dst.join("cut.txt"), b"old").unwrap();

    // Another page first, so that Ctrl+1 is what brings the file lists up.
    app.press(cx, &key("6"));
    assert_eq!(page(&app, cx), Page::Settings);
    app.press(cx, &key("1"));
    assert_eq!(page(&app, cx), Page::Files);
    assert!(list_has_keyboard(&app, cx, Side::Left), "Ctrl+1 puts the keyboard in the left list");

    type_folder(&app, cx, Side::Left, &src, &["cut.txt"]);
    assert!(list_has_keyboard(&app, cx, Side::Left), "Enter in the path field goes back to the list");
    // Tab goes to the other list and back.
    app.press(cx, "tab");
    assert!(list_has_keyboard(&app, cx, Side::Right), "Tab moves to the right list");
    type_folder(&app, cx, Side::Right, &dst, &["cut.txt"]);
    app.press(cx, "tab");
    assert!(list_has_keyboard(&app, cx, Side::Left), "Tab moves back to the left list");

    // Select the file with the arrow keys and copy it across.
    app.press(cx, "down");
    app.press(cx, "home");
    assert_eq!(app.selected(cx, Side::Left), ["cut.txt"]);
    app.press(cx, "f5");
    app.wait(cx, "the question", |window, _| window.try_find("answer-0").is_some());
    let queue = cx.update(|cx| SharedQueue::get(cx));
    let choices = queue.read_with(cx, |q, _| q.state.questions()[0].choices.clone());
    let skip = choices.iter().position(|c| *c == Choice::Skip).expect("Skip is offered");
    let replace = choices.iter().position(|c| *c == Choice::Overwrite).expect("Replace is offered");
    // The keyboard starts on the safe answer, never on the one that replaces.
    assert!(app.focused(cx, &format!("answer-{skip}")), "the question opens with the keyboard on Skip");

    // Escape puts the dialog away without answering; the job keeps waiting.
    app.press(cx, "escape");
    assert!(!app.has(cx, "answer-0"), "Escape closed the dialog");
    assert_eq!(queue.read_with(cx, |q, _| q.state.questions().len()), 1, "the question is still open");
    assert_eq!(std::fs::read(dst.join("cut.txt")).unwrap(), b"old");

    // The Queue page: select the job, Enter brings the question back, Enter gives the safe answer.
    app.press(cx, &key("2"));
    assert_eq!(page(&app, cx), Page::Queue);
    assert!(app.focused(cx, "job-list"), "Ctrl+2 puts the keyboard in the job list");
    app.press(cx, "down");
    // Shift+F10 opens the menu of the selected job; Escape closes it.
    app.press(cx, "shift-f10");
    assert!(app.with(cx, |window, _| !window.find_all_by_label("Remove from the list").is_empty()), "the job menu");
    app.press(cx, "escape");
    assert!(app.with(cx, |window, _| window.find_all_by_label("Remove from the list").is_empty()));
    app.press(cx, "enter");
    app.wait(cx, "the question to come back", |window, _| window.try_find("answer-0").is_some());
    app.press(cx, "enter");
    app.wait(cx, "the job to finish", |_, cx| {
        let q = SharedQueue::get(cx).read(cx);
        q.state.questions().is_empty() && q.state.jobs().all(|j| j.state.is_finished())
    });
    assert_eq!(std::fs::read(dst.join("cut.txt")).unwrap(), b"old", "Enter skipped; nothing was replaced");

    // Remove the finished job with Delete.
    assert_eq!(jobs_in_queue(cx), 1);
    app.press(cx, "delete");
    app.wait(cx, "the finished job to leave the list", |_, cx| SharedQueue::get(cx).read(cx).state.jobs().count() == 0);

    // Once more, this time replacing: Tab to "Replace", then Enter.
    app.press(cx, &key("1"));
    assert!(list_has_keyboard(&app, cx, Side::Left));
    assert_eq!(app.selected(cx, Side::Left), ["cut.txt"], "the selection is kept");
    app.press(cx, "f5");
    app.wait(cx, "the second question", |window, _| window.try_find("answer-0").is_some());
    app.tab_to(cx, &format!("answer-{replace}"));
    app.press(cx, "enter");
    app.wait(cx, "the file to be replaced", |_, _| std::fs::read(dst.join("cut.txt")).unwrap() == b"the new version");
    app.wait(cx, "the job to finish", |_, cx| {
        SharedQueue::get(cx).read(cx).state.jobs().all(|j| j.state == JobState::Done)
    });
    app.press(cx, &key("2"));
    app.press(cx, "down");
    app.press(cx, "delete");
    app.wait(cx, "the queue to be empty", |_, cx| SharedQueue::get(cx).read(cx).state.jobs().count() == 0);
    app.finish(cx);
}

#[gpui_kit::test]
async fn files_are_copied_and_pasted_between_the_lists_by_keyboard_only(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    let (src, dst) = (app.folder("from"), app.folder("to"));
    std::fs::write(src.join("a.txt"), b"a").unwrap();
    std::fs::write(src.join("b.txt"), b"b").unwrap();

    app.press(cx, &key("1"));
    type_folder(&app, cx, Side::Left, &src, &["a.txt", "b.txt"]);
    app.press(cx, "tab");
    type_folder(&app, cx, Side::Right, &dst, &[]);
    // Pasting with nothing copied says so and starts nothing.
    app.press(cx, &key("v"));
    assert_eq!(jobs_in_queue(cx), 0);

    app.press(cx, "tab");
    app.press(cx, &key("a"));
    assert_eq!(app.selected(cx, Side::Left), ["a.txt", "b.txt"]);
    app.press(cx, &key("c"));
    app.press(cx, "tab");
    assert!(list_has_keyboard(&app, cx, Side::Right));
    app.press(cx, &key("v"));
    app.wait(cx, "the pasted files", |_, _| dst.join("a.txt").exists() && dst.join("b.txt").exists());
    assert!(src.join("a.txt").exists(), "Ctrl+C then Ctrl+V copies; the originals stay");
    app.wait(cx, "the right list to show them", |_, cx| {
        app.shell.read(cx).files.read(cx).pane(Side::Right).read(cx).names(cx) == ["a.txt", "b.txt"]
    });

    // Ctrl+X then Ctrl+V moves, once.
    let third = app.folder("third");
    app.press(cx, "home");
    assert_eq!(app.selected(cx, Side::Right), ["a.txt"]);
    app.press(cx, &key("x"));
    app.press(cx, "tab");
    type_folder(&app, cx, Side::Left, &third, &[]);
    app.press(cx, &key("v"));
    app.wait(cx, "the moved file", |_, _| third.join("a.txt").exists() && !dst.join("a.txt").exists());
    assert!(dst.join("b.txt").exists());
    app.wait(cx, "the right list to drop the moved file", |_, cx| {
        app.shell.read(cx).files.read(cx).pane(Side::Right).read(cx).names(cx) == ["b.txt"]
    });
    assert_eq!(pane_names(&app, cx, Side::Left), ["a.txt"]);
    app.finish(cx);
}

#[gpui_kit::test]
async fn deleting_asks_with_the_keyboard_on_cancel(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    let dir = app.folder("work");
    std::fs::write(dir.join("final.txt"), b"text").unwrap();
    app.press(cx, &key("1"));
    type_folder(&app, cx, Side::Left, &dir, &["final.txt"]);
    app.press(cx, "down");
    assert_eq!(app.selected(cx, Side::Left), ["final.txt"]);

    // Enter in a destructive confirmation is Cancel.
    app.press(cx, "shift-delete");
    assert!(app.has(cx, "ok") && app.focused(cx, "cancel"), "the keyboard starts on Cancel");
    app.press(cx, "enter");
    app.frame(cx);
    assert!(!app.has(cx, "ok"), "Enter closed the dialog");
    assert!(dir.join("final.txt").exists(), "Enter deleted nothing");
    assert_eq!(jobs_in_queue(cx), 0);

    // Escape is Cancel too.
    app.press(cx, "shift-delete");
    assert!(app.has(cx, "ok"));
    app.press(cx, "escape");
    app.frame(cx);
    assert!(!app.has(cx, "ok"), "Escape closed the dialog");
    assert!(dir.join("final.txt").exists());

    // Deleting takes a deliberate Tab to the button, then Enter.
    app.press(cx, "shift-delete");
    app.tab_to(cx, "ok");
    app.press(cx, "enter");
    app.wait(cx, "the delete", |_, _| !dir.join("final.txt").exists());
    app.finish(cx);
}

#[gpui_kit::test]
async fn the_file_menu_and_the_prompts_work_from_the_keyboard(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    let dir = app.folder("work");
    std::fs::write(dir.join("draft.txt"), b"text").unwrap();
    app.press(cx, &key("1"));
    type_folder(&app, cx, Side::Left, &dir, &["draft.txt"]);
    app.press(cx, "down");

    // Shift+F10 opens the menu of the selection; Escape closes it.
    let menu_open = |app: &TestApp, cx: &mut TestAppContext| {
        app.with(cx, |window, _| !window.find_all_by_label("Copy to the other side").is_empty())
    };
    assert!(!menu_open(&app, cx));
    app.press(cx, "shift-f10");
    assert!(menu_open(&app, cx), "Shift+F10 opens the file menu");
    app.press(cx, "escape");
    assert!(!menu_open(&app, cx), "Escape closes it");

    // F2: Escape leaves the prompt without renaming; Enter renames.
    app.press(cx, "f2");
    assert!(app.has(cx, "prompt-ok"), "the rename prompt is open");
    app.press(cx, "escape");
    app.frame(cx);
    assert!(!app.has(cx, "prompt-ok"), "Escape closed the prompt");
    assert!(dir.join("draft.txt").exists());
    app.press(cx, "f2");
    app.press(cx, &key("a"));
    app.type_text(cx, "final.txt");
    app.press(cx, "enter");
    app.wait(cx, "the rename", |_, _| dir.join("final.txt").exists() && !dir.join("draft.txt").exists());

    // Alt+Enter (Cmd+I on macOS) shows the properties; Enter (on Close) puts them away.
    app.wait(cx, "the list to show the new name", |_, cx| {
        app.shell.read(cx).files.read(cx).pane(Side::Left).read(cx).names(cx) == ["final.txt"]
    });
    app.press(cx, "home");
    assert_eq!(app.selected(cx, Side::Left), ["final.txt"]);
    app.press(cx, if cfg!(target_os = "macos") { "cmd-i" } else { "alt-enter" });
    app.wait(cx, "the properties", |window, _| window.try_find("facts-close").is_some());
    assert_eq!(app.label(cx, "fact-0").as_deref(), Some("Name: final.txt"));
    let size = app.with(cx, |window, _| {
        window.elements().iter().filter_map(|e| e.label().map(|l| l.to_string())).find(|l| l.starts_with("Size: "))
    });
    assert_eq!(size.as_deref(), Some("Size: 4 bytes"));
    app.press(cx, "enter");
    app.frame(cx);
    assert!(!app.has(cx, "facts-close"));

    // F1 lists the shortcuts; Escape closes the list.
    app.press(cx, "f1");
    assert!(app.has(cx, "shortcut-0-keys"), "F1 opens the list of shortcuts");
    app.press(cx, "escape");
    app.frame(cx);
    assert!(!app.has(cx, "shortcut-0-keys"));
    app.finish(cx);
}

#[gpui_kit::test]
async fn a_sync_job_is_made_in_the_editor_by_keyboard_only(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    let (left, right) = (app.folder("left"), app.folder("right"));
    app.press(cx, &key("4"));
    assert_eq!(page(&app, cx), Page::Sync);
    app.tab_to(cx, "sync-new");
    app.press(cx, "enter");
    assert!(app.has(cx, "job-save"), "Enter on “New job” opens the editor");

    app.tab_to(cx, "job-name");
    app.type_text(cx, "footage");
    app.tab_to(cx, "pair-0-left");
    app.type_text(cx, &left.display().to_string());
    app.tab_to(cx, "pair-0-right");
    app.type_text(cx, &right.display().to_string());
    // The three modes are one stop for Tab; the arrow keys choose among them.
    app.tab_to(cx, "mode-two-way");
    app.press(cx, "down");
    app.tab_to(cx, "job-save");
    app.press(cx, "enter");

    let jobs = Jobs::load(&app.core.paths.jobs_file()).unwrap();
    assert_eq!(jobs.jobs.len(), 1, "the job was saved");
    let job = &jobs.jobs[0];
    assert_eq!((job.name.as_str(), job.mode), ("footage", Mode::Mirror));
    let at = |p: &std::path::Path| ls_engine::Location::local(ls_backends::LocalBackend::vpath_for(p).unwrap());
    assert_eq!((&job.pairs[0].left, &job.pairs[0].right), (&at(&left), &at(&right)));
    assert!(app.has(cx, "sync-job-footage"), "back on the list, with the job on it");
    app.finish(cx);
}

#[gpui_kit::test]
async fn the_sync_preview_is_worked_from_the_keyboard(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    let (left, right) = (app.folder("left"), app.folder("right"));
    std::fs::write(left.join("one.txt"), b"1").unwrap();
    std::fs::write(left.join("two.txt"), b"2").unwrap();
    let at = |p: &std::path::Path| ls_engine::Location::local(ls_backends::LocalBackend::vpath_for(p).unwrap());
    let mut job = ls_sync::SyncJob::new("pair", at(&left), at(&right), Mode::Mirror);
    job.deleted = ls_sync::DeletionPolicy::Permanent;
    let center = cx.update(|cx| crate::sync::center::SharedSync::get(cx));
    center.update(cx, |c, cx| c.save_job(None, job, cx)).unwrap();

    app.press(cx, &key("4"));
    app.tab_to(cx, "sync-compare-pair");
    app.press(cx, "enter");
    app.wait(cx, "the comparison", |window, _| window.try_find("sync-synchronize").is_some());
    let preview = app.shell.read_with(cx, |shell, cx| shell.sync.read(cx).preview()).expect("the preview is open");
    let actions = |app: &TestApp, cx: &mut TestAppContext| -> Vec<String> {
        (0..2).map(|n| app.label(cx, &format!("row-{n}-action")).unwrap_or_default()).collect()
    };
    let before = actions(&app, cx);

    // Into the table with Tab, to a row with the arrow keys, N leaves that row alone.
    app.tab_to(cx, "table");
    app.press(cx, "down");
    assert_eq!(app.label(cx, "plan-selection").as_deref(), Some("1 item selected"));
    app.press(cx, "n");
    let after = actions(&app, cx);
    assert_ne!(after, before, "N changed what happens to the selected row");
    assert_eq!(after.iter().filter(|a| *a != &before[0]).count(), 1, "only the selected row changed: {after:?}");
    // R puts it back.
    app.press(cx, "r");
    assert_eq!(actions(&app, cx), before);

    // Ctrl+Enter synchronizes.
    app.press(cx, &key("enter"));
    app.wait(cx, "the run", |_, cx| preview.read(cx).phase() == crate::sync::preview::Phase::Done);
    assert!(right.join("one.txt").exists() && right.join("two.txt").exists());
    // Alt+Left goes back to the jobs.
    app.press(cx, if cfg!(target_os = "macos") { "cmd-[" } else { "alt-left" });
    app.frame(cx);
    assert!(app.has(cx, "sync-job-pair"));
    app.finish(cx);
}

// ---------------------------------------------------------------------------
// Names for screen readers
// ---------------------------------------------------------------------------

/// Roles a person operates or reads a value from. Each needs a name.
///
/// `Role::Tree` is left out on purpose: the only tree is the toolkit's
/// navigation list, and the toolkit gives the tree itself no name and no way
/// to set one (gpui-component 1.0.0, `src/sidebar/menu.rs`, where the menu is
/// drawn with `.role(Role::Tree)` and nothing else). Its entries are named.
const NAMED_ROLES: [Role; 20] = [
    Role::Button,
    Role::TextInput,
    Role::MultilineTextInput,
    Role::PasswordInput,
    Role::SearchInput,
    Role::CheckBox,
    Role::Switch,
    Role::RadioButton,
    Role::RadioGroup,
    Role::ComboBox,
    Role::Slider,
    Role::Link,
    Role::MenuItem,
    Role::Tab,
    Role::Grid,
    Role::Table,
    Role::List,
    Role::TreeItem,
    Role::ProgressIndicator,
    Role::Dialog,
];

/// Every element on screen with one of [`NAMED_ROLES`] and no name, as text.
fn unnamed(app: &TestApp, cx: &mut TestAppContext, place: &str) -> Vec<String> {
    app.with(cx, |window, _| {
        window
            .elements()
            .iter()
            .filter(|e| e.role().is_some_and(|r| NAMED_ROLES.contains(&r)))
            .filter(|e| e.label().is_none_or(|l| l.trim().is_empty()))
            .map(|e| {
                let tail: Vec<String> = e.path().iter().rev().take(3).rev().map(|id| format!("{id:?}")).collect();
                format!("{place}: {:?} at {}", e.role().unwrap(), tail.join(" / "))
            })
            .collect()
    })
}

#[gpui_kit::test]
async fn every_interactive_element_has_a_name(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    // Something on every page: files in the lists, a finished and a failed-looking job, a sync job.
    let (src, dst) = (app.folder("new"), app.folder("old"));
    std::fs::write(src.join("cut.txt"), b"x").unwrap();
    app.open_folder(cx, Side::Left, &src);
    app.open_folder(cx, Side::Right, &dst);
    app.press(cx, &key("1"));
    app.press(cx, "down");
    app.press(cx, "f5");
    app.wait(cx, "the copy", |_, _| dst.join("cut.txt").exists());
    app.wait(cx, "the job to finish", |_, cx| {
        let q = SharedQueue::get(cx).read(cx);
        q.state.jobs().count() == 1 && q.state.jobs().all(|j| j.state.is_finished())
    });
    let at = |p: &std::path::Path| ls_engine::Location::local(ls_backends::LocalBackend::vpath_for(p).unwrap());
    let center = cx.update(|cx| crate::sync::center::SharedSync::get(cx));
    center
        .update(cx, |c, cx| c.save_job(None, ls_sync::SyncJob::new("pair", at(&src), at(&dst), Mode::Update), cx))
        .unwrap();

    let mut missing = vec![];
    let mut seen = 0;
    for (n, page) in Page::ALL.into_iter().enumerate() {
        app.press(cx, &key(&(n + 1).to_string()));
        app.frame(cx);
        assert_eq!(self::page(&app, cx), page);
        seen += app.with(cx, |window, _| {
            window.elements().iter().filter(|e| e.role().is_some_and(|r| NAMED_ROLES.contains(&r))).count()
        });
        missing.extend(unnamed(&app, cx, page.title()));
    }
    assert!(seen > 80, "the walk saw the pages' controls ({seen})");

    // The forms and dialogs that open on top of the pages.
    app.press(cx, &key("4"));
    app.tab_to(cx, "sync-new");
    app.press(cx, "enter");
    assert!(app.has(cx, "job-save"));
    missing.extend(unnamed(&app, cx, "Sync job editor"));
    app.tab_to(cx, "job-cancel");
    app.press(cx, "enter");

    app.tab_to(cx, "sync-compare-pair");
    app.press(cx, "enter");
    app.wait(cx, "the comparison", |window, _| window.try_find("sync-synchronize").is_some());
    missing.extend(unnamed(&app, cx, "Sync preview"));

    app.press(cx, &key("5"));
    app.tab_to(cx, "remote-add");
    app.press(cx, "enter");
    assert!(app.has(cx, "remote-save"));
    missing.extend(unnamed(&app, cx, "Remote form"));

    app.press(cx, &key("1"));
    app.press(cx, "f2");
    assert!(app.has(cx, "prompt-ok"));
    missing.extend(unnamed(&app, cx, "Rename prompt"));
    app.press(cx, "escape");
    app.press(cx, "shift-delete");
    assert!(app.has(cx, "ok"));
    missing.extend(unnamed(&app, cx, "Delete confirmation"));
    app.press(cx, "escape");
    app.press(cx, "shift-f10");
    missing.extend(unnamed(&app, cx, "File menu"));
    app.press(cx, "escape");
    app.press(cx, "f1");
    missing.extend(unnamed(&app, cx, "Keyboard shortcuts"));
    app.press(cx, "escape");
    app.press(cx, "shift-f1");
    assert!(app.has(cx, "about-close"));
    missing.extend(unnamed(&app, cx, "About"));
    app.press(cx, "escape");
    assert!(!app.has(cx, "about-close"));

    // The file tools and the queue tools (UI-1, UI-4 to UI-8, UI-11), opened by their keys.
    app.press(cx, &key("1"));
    app.press(cx, &key("t"));
    assert!(app.has(cx, "left-tab-1"), "a second tab is open");
    app.wait(cx, "the new tab to be read", |_, cx| {
        let pane = app.shell.read(cx).files.read(cx).pane(Side::Left).read(cx);
        !pane.is_loading() && !pane.names(cx).is_empty()
    });
    app.press(cx, &key("shift-b"));
    app.press(cx, &key("shift-d"));
    assert!(app.has(cx, "files-message"));
    missing.extend(unnamed(&app, cx, "Files with tabs, browsing together and marked differences"));
    app.press(cx, "home");
    app.press(cx, "shift-f2");
    assert!(app.has(cx, "rename-ok"));
    missing.extend(unnamed(&app, cx, "Batch rename"));
    app.press(cx, "escape");
    assert!(!app.has(cx, "rename-ok"));
    app.press(cx, &key("shift-f"));
    assert!(app.has(cx, "search-start"));
    missing.extend(unnamed(&app, cx, "Search"));
    app.press(cx, "escape");
    app.press(cx, "space");
    assert!(app.has(cx, "preview-close"));
    app.wait(cx, "the preview", |window, _| window.try_find("preview-loading").is_none());
    missing.extend(unnamed(&app, cx, "Preview"));
    app.press(cx, "escape");
    app.press(cx, &key("shift-k"));
    assert!(app.has(cx, "links-close"));
    missing.extend(unnamed(&app, cx, "Share links"));
    app.press(cx, "escape");
    app.press(cx, &key("2"));
    app.tab_to(cx, "job-list");
    app.press(cx, "down");
    app.press(cx, "i");
    assert!(app.has(cx, "inspect-close"));
    missing.extend(unnamed(&app, cx, "Transfer details"));
    app.press(cx, "escape");
    app.press(cx, "shift-l");
    assert!(app.has(cx, "limits-ok"));
    missing.extend(unnamed(&app, cx, "Speed limits"));
    app.press(cx, "escape");
    assert!(!app.has(cx, "limits-ok"));
    app.press(cx, &key("3"));
    app.tab_to(cx, "download-grouping");
    app.press(cx, "enter");
    missing.extend(unnamed(&app, cx, "Downloads in groups"));

    missing.sort();
    missing.dedup();
    assert!(missing.is_empty(), "interactive elements without an accessible name:\n{}", missing.join("\n"));
    app.finish(cx);
}

#[gpui_kit::test]
async fn names_say_what_icon_buttons_and_fields_are(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    let dir = app.folder("work");
    std::fs::write(dir.join("a.txt"), b"x").unwrap();
    app.open_folder(cx, Side::Left, &dir);
    for (id, name) in [
        ("left-up", "Go to the folder above (Backspace)"),
        ("left-refresh", "Read this folder again (Ctrl+R)"),
        ("left-path", "Path of the left side"),
        ("right-path", "Path of the right side"),
    ] {
        assert_eq!(app.label(cx, id).as_deref(), Some(name), "{id}");
    }
    let grids: Vec<String> = app.with(cx, |window, _| {
        window.find_all_by_role(Role::Grid).iter().filter_map(|e| e.label().map(|l| l.to_string())).collect()
    });
    assert_eq!(grids.len(), 2, "{grids:?}");
    assert!(grids[0].starts_with("Files on the left side, in "), "{grids:?}");
    assert!(grids[1].starts_with("Files on the right side, in "), "{grids:?}");
    // A row says what it is and whether it is selected, in words.
    app.press(cx, &key("1"));
    app.press(cx, "down");
    let rows: Vec<String> = app.with(cx, |window, _| {
        window.find_all_by_role(Role::Row).iter().filter_map(|e| e.label().map(|l| l.to_string())).collect()
    });
    assert!(rows.iter().any(|r| r == "a.txt, file, selected"), "{rows:?}");

    app.press(cx, &key("6"));
    for (id, name) in [("connections", "Connections per file"), ("retries", "Retries")] {
        assert_eq!(app.label(cx, id).as_deref(), Some(name), "{id}");
    }
    assert!(app.has(cx, "high-contrast") && app.has(cx, "settings-shortcuts"));
    app.finish(cx);
}

#[gpui_kit::test]
async fn the_log_page_shows_lines_without_secrets_and_copies_them(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    let mark = "log-page-test-7f3a";
    crate::log::error(
        "connection",
        None,
        &format!("{mark} GET https://files.example/a?X-Amz-Signature=abcdef0123 password=hunter2"),
    );
    app.press(cx, &key("7"));
    assert_eq!(page(&app, cx), Page::Log);
    assert!(app.focused(cx, "log-page"), "Ctrl+7 puts the keyboard on the log");
    let shown: Vec<String> = app.with(cx, |window, _| {
        window.elements().iter().filter_map(|e| e.label().map(|l| l.to_string())).filter(|l| l.contains(mark)).collect()
    });
    assert_eq!(shown.len(), 1, "{shown:?}");
    assert!(shown[0].contains("error") && shown[0].contains("connection"), "the level is a word: {shown:?}");
    assert!(!shown[0].contains("hunter2") && !shown[0].contains("abcdef0123"), "secrets are removed: {shown:?}");
    assert!(shown[0].contains("https://files.example/a"), "the address stays: {shown:?}");

    // Ctrl+C copies the whole log as text.
    app.press(cx, &key("c"));
    let copied = cx.read_from_clipboard().and_then(|item| item.text()).unwrap_or_default();
    assert!(copied.contains(mark) && !copied.contains("hunter2"), "{copied}");

    // The details of a failure are redacted again, whatever they are given.
    app.with(cx, |window, cx| {
        crate::logpage::open_details(
            "Details",
            "What was reported.",
            vec!["Authorization: Bearer abc.def.ghi".to_string(), "plain line".to_string()],
            window,
            cx,
        )
    });
    app.frame(cx);
    assert!(app.focused(cx, "details-close"), "the keyboard starts on Close");
    let first = app.label(cx, "details-line-0").unwrap();
    assert!(!first.contains("abc.def.ghi") && first.contains(crate::log::REMOVED), "{first}");
    assert_eq!(app.label(cx, "details-line-1").as_deref(), Some("plain line"));
    app.press(cx, "escape");
    app.frame(cx);
    assert!(!app.has(cx, "details-close"));
    app.finish(cx);
}

#[gpui_kit::test]
async fn the_navigation_list_is_worked_with_tab_and_the_arrow_keys(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    // Tab until the keyboard is in the navigation list, then the arrow keys and Enter.
    let mut reached = false;
    for _ in 0..80 {
        let in_tree = app.with(cx, |window, _| {
            window
                .elements()
                .iter()
                .any(|e| e.focused() == Some(true) && matches!(e.role(), Some(Role::Tree | Role::TreeItem)))
        });
        if in_tree {
            reached = true;
            break;
        }
        app.press(cx, "tab");
    }
    assert!(reached, "Tab reaches the navigation list");
    assert_eq!(page(&app, cx), Page::Files);
    app.press(cx, "down");
    app.press(cx, "enter");
    assert_eq!(page(&app, cx), Page::Queue, "Down then Enter opens the next page");
    app.press(cx, "down");
    app.press(cx, "enter");
    assert_eq!(page(&app, cx), Page::Downloads);
    // The lists of jobs are stops for Tab as well as targets of Ctrl+2.
    app.tab_to(cx, "download-list");
    app.press(cx, &key("2"));
    app.press(cx, "shift-tab");
    assert!(!app.focused(cx, "job-list"));
    app.tab_to(cx, "job-list");
    app.finish(cx);
}

#[gpui_kit::test]
async fn high_contrast_is_switched_from_the_keyboard_and_kept(cx: &mut TestAppContext) {
    use gpui_kit::component::Theme;
    let app = TestApp::start(cx).await;
    // The switch follows the system where the system can be asked; this test needs it free.
    let forced = cx.update(|cx| crate::bridge::Shared::get(cx).read(cx).os_high_contrast == Some(true));
    if forced {
        app.finish(cx);
        return;
    }
    app.press(cx, &key("6"));
    app.tab_to(cx, "high-contrast");
    app.press(cx, "space");
    app.frame(cx);
    let (on, worst) = cx.update(|cx| {
        let on = crate::bridge::Shared::get(cx).read(cx).high_contrast_on();
        let colors = Theme::global(cx).colors;
        (on, crate::theme::failures(&colors, crate::theme::HIGH))
    });
    assert!(on, "Space on the switch turns high contrast on");
    assert_eq!(worst, [], "every text pair is at 7:1 or more");
    let saved = |app: &TestApp| ls_config::Settings::load(&app.core.paths).unwrap().ui.high_contrast;
    assert!(saved(&app), "the choice is saved in the settings for the next start");

    app.press(cx, "space");
    app.frame(cx);
    let (on, worst) = cx.update(|cx| {
        let on = crate::bridge::Shared::get(cx).read(cx).high_contrast_on();
        (on, crate::theme::failures(&Theme::global(cx).colors, crate::theme::AA))
    });
    assert!(!on);
    assert_eq!(worst, [], "the ordinary look keeps every text pair at 4.5:1 or more");
    assert!(!saved(&app));
    app.finish(cx);
}

// ---------------------------------------------------------------------------
// Everything fits the window
// ---------------------------------------------------------------------------

/// Controls that reach past the left or right edge of the window. Pages
/// scroll up and down only, so these cannot be reached with a pointer.
fn cut_off(app: &TestApp, cx: &mut TestAppContext, place: &str) -> Vec<String> {
    const ROLES: [Role; 8] = [
        Role::Button,
        Role::TextInput,
        Role::PasswordInput,
        Role::CheckBox,
        Role::Switch,
        Role::RadioButton,
        Role::ComboBox,
        Role::Tab,
    ];
    app.with(cx, |window, _| {
        let width = window.viewport_size().width;
        window
            .elements()
            .iter()
            .filter(|e| e.role().is_some_and(|r| ROLES.contains(&r)) && e.bounds().size.width > gpui_kit::px(0.))
            // The lists of files scroll sideways under their headings.
            .filter(|e| !e.label().is_some_and(|l| l.starts_with("Sort by ")))
            .filter(|e| e.bounds().right() > width + gpui_kit::px(1.) || e.bounds().left() < gpui_kit::px(-1.))
            .map(|e| {
                format!(
                    "{place}: {:?} {:?} from {} to {}",
                    e.role().unwrap(),
                    e.label(),
                    e.bounds().left(),
                    e.bounds().right()
                )
            })
            .collect()
    })
}

#[gpui_kit::test]
async fn every_control_fits_the_smallest_window(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    cx.simulate_window_resize(app.window, crate::SMALLEST_WINDOW);
    let long = "a rather long name that somebody gave to a folder of scanned documents and photographs";
    let (src, dst) = (app.folder(long), app.folder("old"));
    std::fs::write(src.join(format!("{long}.txt")), b"x").unwrap();
    app.open_folder(cx, Side::Left, &src);
    app.open_folder(cx, Side::Right, &dst);
    let at = |p: &std::path::Path| ls_engine::Location::local(ls_backends::LocalBackend::vpath_for(p).unwrap());
    let center = cx.update(|cx| crate::sync::center::SharedSync::get(cx));
    let mut job = ls_sync::SyncJob::new(long, at(&src), at(&dst), Mode::Update);
    job.description = long.repeat(3);
    center.update(cx, |c, cx| c.save_job(None, job, cx)).unwrap();
    cx.update(|cx| {
        let add = |s: &mut crate::bridge::AppState, cx: &mut gpui_kit::Context<_>| {
            s.edit_bookmarks(cx, |b| {
                b.add(&long.repeat(2), "", at(&src).path.as_str())?;
                b.add_bookmark(ls_config::Bookmark {
                    name: long.into(),
                    path: at(&dst).path.as_str().into(),
                    left: Some(ls_config::Place { remote: String::new(), path: at(&src).path.as_str().into() }),
                    ..Default::default()
                })
            })
        };
        crate::bridge::Shared::get(cx).update(cx, add).unwrap();
    });
    // A job that fails with a long explanation.
    let missing = ls_engine::Action::Copy { from: at(&src.join("gone.txt")), to: at(&dst.join("gone.txt")), size: 1 };
    let spec = ls_engine::JobSpec::batch(long, vec![(0, missing)]);
    app.core.rt.block_on(app.core.engine.submit(spec)).unwrap();
    app.wait(cx, "the job to fail", |_, cx| {
        let q = SharedQueue::get(cx).read(cx);
        q.state.jobs().count() == 1 && q.state.jobs().all(|j| j.state.is_finished())
    });

    let mut out = vec![];
    for (n, page) in Page::ALL.into_iter().enumerate() {
        app.press(cx, &key(&(n + 1).to_string()));
        app.frame(cx);
        out.extend(cut_off(&app, cx, page.title()));
    }
    app.press(cx, &key("4"));
    app.tab_to(cx, "sync-new");
    app.press(cx, "enter");
    assert!(app.has(cx, "job-save"));
    out.extend(cut_off(&app, cx, "Sync job editor"));
    app.tab_to(cx, "job-cancel");
    app.press(cx, "enter");
    let compare = format!("sync-compare-{long}");
    app.tab_to(cx, &compare);
    app.press(cx, "enter");
    app.wait(cx, "the comparison", |window, _| window.try_find("sync-synchronize").is_some());
    out.extend(cut_off(&app, cx, "Sync preview"));
    app.press(cx, &key("5"));
    app.tab_to(cx, "remote-add");
    app.press(cx, "enter");
    for kind in ["kind-sftp", "kind-ftp", "kind-s3", "kind-storj", "kind-local"] {
        app.click(cx, kind);
        out.extend(cut_off(&app, cx, kind));
    }
    app.press(cx, &key("1"));
    for (name, open) in [
        ("Rename prompt", "f2"),
        ("Delete confirmation", "shift-delete"),
        ("File menu", "shift-f10"),
        ("Keyboard shortcuts", "f1"),
        ("About", "shift-f1"),
        ("Batch rename", "shift-f2"),
        ("Search", &key("shift-f")),
        ("Preview", "space"),
        ("Share links", &key("shift-k")),
    ] {
        app.press(cx, open);
        out.extend(cut_off(&app, cx, name));
        app.press(cx, "escape");
    }
    app.press(cx, &key("2"));
    app.tab_to(cx, "job-list");
    app.press(cx, "down");
    for (name, open) in [("Transfer details", "i"), ("Speed limits", "shift-l"), ("Log of a job", "d")] {
        app.press(cx, open);
        out.extend(cut_off(&app, cx, name));
        app.press(cx, "escape");
    }
    assert!(out.is_empty(), "controls outside the window:\n{}", out.join("\n"));
    app.finish(cx);
}
