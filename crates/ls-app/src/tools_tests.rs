//! The file tools and the queue tools in the real window: tabs, filter,
//! search, batch rename, preview, browsing together, comparing, the order of
//! the queue, limits, the detail view and the groups of the downloads
//! (UI-1, UI-4 to UI-8, UI-11).

use crate::files::FilesPage;
use crate::files::extras::{PreviewState, SearchState};
use crate::files::table::Side;
use crate::files::tools::{Mark, SavedTabs};
use crate::queue::SharedQueue;
use crate::ui_tests::TestApp;
use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{AppContext as _, TestAppContext};
use ls_backends::LocalBackend;
use ls_engine::{Dest, JobId, JobSpec, Location, UrlSource};
use std::path::Path;
use std::time::{Duration, SystemTime};

const MODIFIER: &str = if cfg!(target_os = "macos") { "cmd" } else { "ctrl" };

fn key(rest: &str) -> String {
    format!("{MODIFIER}-{rest}")
}

fn at(path: &Path) -> Location {
    Location::local(LocalBackend::vpath_for(path).unwrap())
}

fn files<R>(app: &TestApp, cx: &mut TestAppContext, read: impl FnOnce(&FilesPage, &gpui_kit::App) -> R) -> R {
    app.shell.read_with(cx, |shell, cx| read(shell.files.read(cx), cx))
}

fn shown(app: &TestApp, cx: &mut TestAppContext, side: Side) -> Location {
    files(app, cx, |f, cx| f.pane(side).read(cx).location().clone())
}

fn wait_listed(app: &TestApp, cx: &mut TestAppContext, side: Side, folder: &Path) {
    let want = at(folder);
    app.wait(cx, "the folder to be shown and read", |_, cx| {
        let pane = app.shell.read(cx).files.read(cx).pane(side).read(cx);
        *pane.location() == want && !pane.is_loading()
    });
}

#[gpui_kit::test]
async fn tabs_keep_their_own_folder_and_selection_and_come_back_after_a_restart(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    let (one, two) = (app.folder("one"), app.folder("two"));
    std::fs::write(one.join("a.txt"), b"a").unwrap();
    std::fs::write(one.join("b.txt"), b"b").unwrap();
    std::fs::write(two.join("z.txt"), b"z").unwrap();
    app.open_folder(cx, Side::Left, &one);
    app.click(cx, "left-row-b.txt");
    assert_eq!(files(&app, cx, |f, _| f.tab_count(Side::Left)), 1);

    // Ctrl+T opens the same folder in a new tab and shows it.
    app.press(cx, &key("t"));
    assert_eq!(files(&app, cx, |f, _| (f.tab_count(Side::Left), f.active_tab(Side::Left))), (2, 1));
    wait_listed(&app, cx, Side::Left, &one);
    app.open_folder(cx, Side::Left, &two);
    assert_eq!(app.names(cx, Side::Left), ["z.txt"]);
    // The tabs say which one is shown, in words.
    assert_eq!(app.label(cx, "left-tab-0").as_deref(), Some("Tab 1 of 2: one"));
    assert_eq!(app.label(cx, "left-tab-1").as_deref(), Some("Tab 2 of 2: two, shown now"));

    // Ctrl+Tab goes round; the first tab still has its folder and its selection.
    app.click(cx, "left-row-z.txt");
    app.press(cx, "ctrl-tab");
    assert_eq!(files(&app, cx, |f, _| f.active_tab(Side::Left)), 0);
    assert_eq!(app.names(cx, Side::Left), ["a.txt", "b.txt"]);
    assert_eq!(app.selected(cx, Side::Left), ["b.txt"]);
    app.press(cx, "ctrl-shift-tab");
    assert_eq!(files(&app, cx, |f, _| f.active_tab(Side::Left)), 1);
    assert_eq!(app.selected(cx, Side::Left), ["z.txt"]);
    // With the pointer.
    app.click(cx, "left-tab-0");
    assert_eq!(shown(&app, cx, Side::Left), at(&one));
    app.click(cx, "right-tab-new");
    assert_eq!(files(&app, cx, |f, _| (f.tab_count(Side::Right), f.active_tab(Side::Right))), (2, 1));

    // What is open is in the app's own state file…
    let saved = SavedTabs::load(&app.core.paths);
    assert_eq!(saved.left.tabs, [at(&one), at(&two)]);
    assert_eq!((saved.left.active, saved.right.tabs.len(), saved.right.active), (0, 2, 1));
    // …and a Files page that starts from it (as after a restart) has the same tabs.
    let again = app.with(cx, |window, cx| cx.new(|cx| FilesPage::new(window, cx)));
    again.read_with(cx, |page, cx| {
        assert_eq!(page.tab_locations(Side::Left, cx), [at(&one), at(&two)]);
        assert_eq!((page.active_tab(Side::Left), page.tab_count(Side::Right), page.active_tab(Side::Right)), (0, 2, 1));
    });
    drop(again);

    // Ctrl+W closes the tab that is shown; the last one stays.
    app.click(cx, "left-row-a.txt");
    app.press(cx, &key("w"));
    assert_eq!(files(&app, cx, |f, _| f.tab_count(Side::Left)), 1);
    assert_eq!(shown(&app, cx, Side::Left), at(&two));
    app.wait(cx, "the list to have the keyboard again", |window, cx| {
        app.shell.read(cx).files.read(cx).pane(Side::Left).read(cx).list_has_focus(window, cx)
    });
    app.press(cx, &key("w"));
    assert_eq!(files(&app, cx, |f, _| f.tab_count(Side::Left)), 1);
    assert_eq!(
        files(&app, cx, |f, _| f.message().map(str::to_string)).as_deref(),
        Some("The last tab of a side stays open.")
    );
    app.click(cx, "right-tab-1-close");
    assert_eq!(files(&app, cx, |f, _| f.tab_count(Side::Right)), 1);
    assert_eq!(SavedTabs::load(&app.core.paths).left.tabs, [at(&two)]);
    app.finish(cx);
}

#[gpui_kit::test]
async fn typing_in_the_filter_narrows_the_list(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    let dir = app.folder("media");
    for name in ["take1.mov", "take2.mov", "notes.txt", "Reel.MOV"] {
        std::fs::write(dir.join(name), b"x").unwrap();
    }
    std::fs::create_dir(dir.join("inside")).unwrap();
    app.open_folder(cx, Side::Left, &dir);
    app.click(cx, "left-row-notes.txt");

    // Ctrl+F puts the keyboard in the filter; a glob must match the whole name.
    app.press(cx, &key("f"));
    assert!(app.focused(cx, "left-filter"));
    app.type_text(cx, "*.mov");
    assert_eq!(app.names(cx, Side::Left), ["Reel.MOV", "take1.mov", "take2.mov"]);
    assert!(app.selected(cx, Side::Left).is_empty(), "what is filtered away is not selected any more");
    let status = app.label(cx, "left-status").unwrap();
    assert!(status.contains("3 items") && status.contains("2 left out by the filter"), "{status}");
    // Plain text matches anywhere in the name.
    app.press(cx, &key("a"));
    app.type_text(cx, "take");
    assert_eq!(app.names(cx, Side::Left), ["take1.mov", "take2.mov"]);
    // Enter goes to the narrowed list.
    app.press(cx, "enter");
    app.wait(cx, "the list to have the keyboard", |window, cx| {
        app.shell.read(cx).files.read(cx).pane(Side::Left).read(cx).list_has_focus(window, cx)
    });
    // Another folder starts unfiltered.
    app.open_folder(cx, Side::Left, &dir.join("inside"));
    assert_eq!(files(&app, cx, |f, cx| f.pane(Side::Left).read(cx).filter_text(cx)), "");
    app.open_folder(cx, Side::Left, &dir);
    assert_eq!(app.names(cx, Side::Left).len(), 5);
    app.finish(cx);
}

#[gpui_kit::test]
async fn search_finds_a_nested_file_and_can_be_stopped(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    let dir = app.folder("project");
    let inner = dir.join("deep").join("inner");
    std::fs::create_dir_all(&inner).unwrap();
    std::fs::write(inner.join("needle.txt"), b"x").unwrap();
    std::fs::write(dir.join("hay.txt"), b"x").unwrap();
    app.open_folder(cx, Side::Left, &dir);
    app.click(cx, "left-row-hay.txt");

    app.press(cx, &key("shift-f"));
    assert!(app.focused(cx, "search-input"), "the search dialog opens with the keyboard in its field");
    app.type_text(cx, "needle");
    app.press(cx, "enter");
    app.wait(cx, "the result", |window, _| window.try_find("search-result-0").is_some());
    assert_eq!(app.label(cx, "search-result-0").as_deref(), Some("deep/inner/needle.txt, file. Show it in the list."));
    app.wait(cx, "the search to finish", |window, _| {
        window.try_find("search-status").is_some_and(|s| s.label().is_some_and(|l| l.starts_with("Finished: 1 found")))
    });
    // Choosing the result shows its folder with the file selected.
    app.click(cx, "search-result-0");
    wait_listed(&app, cx, Side::Left, &inner);
    app.wait(cx, "the file to be selected", |_, cx| {
        app.shell.read(cx).files.read(cx).pane(Side::Left).read(cx).selected_names(cx) == ["needle.txt"]
    });
    assert!(!app.has(cx, "search-input"), "the dialog closed");

    // Stopping: nothing more arrives, and the dialog says that it was stopped.
    let pane = files(&app, cx, |f, _| f.pane(Side::Left).clone());
    let search = app.with(cx, |window, cx| crate::files::extras::open_search(pane.downgrade(), at(&dir), window, cx));
    app.frame(cx);
    app.type_text(cx, "needle");
    app.with(cx, |_, cx| {
        search.update(cx, |s, cx| {
            s.start(cx);
            assert_eq!(s.state, SearchState::Running);
            s.stop(cx);
        })
    });
    app.frame(cx);
    std::thread::sleep(Duration::from_millis(200));
    app.frame(cx);
    search.read_with(cx, |s, _| {
        assert_eq!(s.state, SearchState::Stopped);
        assert!(s.found.is_empty(), "results of a stopped search are not delivered");
        assert!(s.status().starts_with("Stopped: nothing found"), "{}", s.status());
    });
    assert!(app.has(cx, "search-start"), "the search can be started again");
    // Nothing typed is said, not searched.
    app.press(cx, &key("a"));
    app.press(cx, "backspace");
    app.click(cx, "search-start");
    assert_eq!(app.label(cx, "search-status").as_deref(), Some("Type a name, or part of one, to search for."));
    app.press(cx, "escape");
    assert!(!app.has(cx, "search-input"));
    app.finish(cx);
}

#[gpui_kit::test]
async fn batch_rename_shows_a_clash_before_anything_happens_and_then_renames(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    let dir = app.folder("shots");
    for name in ["a.txt", "b.txt", "c.txt", "keep.txt"] {
        std::fs::write(dir.join(name), name.as_bytes()).unwrap();
    }
    app.open_folder(cx, Side::Left, &dir);
    app.click(cx, "left-row-a.txt");
    let pane = files(&app, cx, |f, _| f.pane(Side::Left).clone());
    app.with(cx, |_, cx| pane.update(cx, |pane, cx| pane.select_names(&["a.txt", "b.txt", "c.txt"], cx)));
    assert_eq!(app.selected(cx, Side::Left), ["a.txt", "b.txt", "c.txt"]);

    app.press(cx, "shift-f2");
    assert!(app.focused(cx, "rename-pattern"), "the dialog opens with the keyboard in the pattern");
    // A pattern without a counter gives every file the same name: a clash, and nothing can be submitted.
    app.press(cx, &key("a"));
    app.type_text(cx, "same.{ext}");
    let verdict = app.label(cx, "rename-verdict").unwrap();
    assert_eq!(verdict, "3 of 3 cannot be renamed like this. Nothing is renamed until every row is fine.");
    assert_eq!(
        app.label(cx, "rename-row-0").as_deref(),
        Some("a.txt → same.txt: Two or more items would be called “same.txt”.")
    );
    app.press(cx, "enter");
    app.click(cx, "rename-ok");
    assert!(app.has(cx, "rename-ok"), "the dialog stays open");
    assert!(dir.join("a.txt").exists() && !dir.join("same.txt").exists(), "nothing was renamed");
    // A name that another file in the folder has is a clash too.
    app.press(cx, &key("a"));
    app.type_text(cx, "keep.{ext}");
    assert!(app.label(cx, "rename-verdict").unwrap().starts_with("3 of 3 cannot"));

    // A pattern with a counter is fine; Enter submits it as one job.
    app.press(cx, &key("a"));
    app.type_text(cx, "clip {n:2}.{ext}");
    assert_eq!(app.label(cx, "rename-row-1").as_deref(), Some("b.txt → clip 02.txt"));
    assert_eq!(app.label(cx, "rename-verdict").as_deref(), Some("3 items will be renamed."));
    app.press(cx, "enter");
    app.wait(cx, "the files to be renamed", |_, _| {
        ["clip 01.txt", "clip 02.txt", "clip 03.txt"].iter().all(|n| dir.join(n).exists())
            && ["a.txt", "b.txt", "c.txt"].iter().all(|n| !dir.join(n).exists())
    });
    assert!(!app.has(cx, "rename-ok"), "the dialog closed");
    assert_eq!(std::fs::read(dir.join("clip 02.txt")).unwrap(), b"b.txt");
    assert!(dir.join("keep.txt").exists());
    let jobs = app.core.rt.block_on(app.core.session.jobs()).unwrap();
    assert_eq!(jobs.len(), 1, "one job for the whole rename");
    assert_eq!((jobs[0].kind, jobs[0].total_items), (ls_engine::JobKind::Batch, 3));
    app.wait(cx, "the pane to show the new names", |_, cx| {
        app.shell.read(cx).files.read(cx).pane(Side::Left).read(cx).names(cx)
            == ["clip 01.txt", "clip 02.txt", "clip 03.txt", "keep.txt"]
    });

    // Find and replace, reached with the keyboard: the modes are one group, the arrows choose.
    app.click(cx, "left-row-keep.txt");
    app.click(cx, "left-batch-rename");
    app.click(cx, "rename-mode-replace");
    app.click(cx, "rename-find");
    assert_eq!(
        app.label(cx, "rename-verdict").as_deref(),
        Some("Type the text to find.")
            .map(|_| "1 of 1 cannot be renamed like this. Nothing is renamed until every row is fine.")
    );
    app.type_text(cx, "keep");
    app.click(cx, "rename-with");
    app.type_text(cx, "final");
    assert_eq!(app.label(cx, "rename-row-0").as_deref(), Some("keep.txt → final.txt"));
    assert_eq!(app.label(cx, "rename-verdict").as_deref(), Some("1 item will be renamed."));
    app.click(cx, "rename-cancel");
    assert!(!app.has(cx, "rename-ok"));
    assert!(dir.join("keep.txt").exists());
    app.finish(cx);
}

#[gpui_kit::test]
async fn space_previews_text_and_says_when_a_file_is_too_large(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    let dir = app.folder("docs");
    std::fs::write(dir.join("notes.txt"), "first line\nsecond line\n").unwrap();
    std::fs::write(dir.join("program.bin"), [0u8, 1, 2, 3, 0, 9]).unwrap();
    // A picture over the limit: only its size matters, it is never read.
    let big = std::fs::File::create(dir.join("huge.png")).unwrap();
    big.set_len(crate::files::tools::IMAGE_PREVIEW_BYTES + 1).unwrap();
    drop(big);
    // A long text: only its beginning is fetched.
    std::fs::write(dir.join("long.log"), "line\n".repeat(120_000)).unwrap();
    app.open_folder(cx, Side::Left, &dir);

    app.click(cx, "left-row-notes.txt");
    app.press(cx, "space");
    app.wait(cx, "the text", |window, _| window.try_find("preview-line-0").is_some());
    assert_eq!(app.label(cx, "preview-line-0").as_deref(), Some("first line"));
    assert_eq!(app.label(cx, "preview-line-1").as_deref(), Some("second line"));
    assert!(app.focused(cx, "preview-close"));
    app.press(cx, "escape");
    assert!(!app.has(cx, "preview-close"));

    app.click(cx, "left-row-huge.png");
    app.click(cx, "left-preview");
    let said = app.label(cx, "preview-nothing").unwrap();
    assert!(said.starts_with("Too large to preview: this picture is 16.0 MiB"), "{said}");
    app.press(cx, "escape");

    app.click(cx, "left-row-long.log");
    app.press(cx, "space");
    app.wait(cx, "the start of the long text", |window, _| window.try_find("preview-note").is_some());
    assert_eq!(
        app.label(cx, "preview-note").as_deref(),
        Some("Too large to preview whole: this is the first 256.0 KiB of 585.9 KiB.")
    );
    app.press(cx, "escape");

    app.click(cx, "left-row-program.bin");
    app.press(cx, "space");
    app.wait(cx, "the answer for a file that is not text", |window, _| window.try_find("preview-nothing").is_some());
    assert!(app.label(cx, "preview-nothing").unwrap().starts_with("This is not a text file or a picture"));
    app.press(cx, "escape");

    // A small picture is fetched whole and handed to the window as a picture.
    let png: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 0x0D, 0x49, 0x48, 0x44, 0x52, 0, 0, 0, 1, 0, 0, 0, 1,
        8, 6, 0, 0, 0, 0x1F, 0x15, 0xC4, 0x89, 0, 0, 0, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0xF8, 0xCF,
        0xC0, 0xF0, 0x1F, 0, 5, 0, 1, 0xFF, 0x89, 0x99, 0x3D, 0x1D, 0, 0, 0, 0, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42,
        0x60, 0x82,
    ];
    std::fs::write(dir.join("dot.png"), png).unwrap();
    let preview = app.with(cx, |window, cx| {
        crate::files::extras::open_preview(at(&dir.join("dot.png")), png.len() as u64, false, window, cx)
    });
    app.wait(cx, "the picture", |_, cx| matches!(preview.read(cx).state, PreviewState::Picture(_)));
    assert!(app.has(cx, "preview-picture"));
    app.press(cx, "escape");
    app.finish(cx);
}

#[gpui_kit::test]
async fn browsing_together_follows_and_offers_to_create_missing_folders(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    let (left, right) = (app.folder("left"), app.folder("right"));
    std::fs::create_dir_all(left.join("shared").join("only-left")).unwrap();
    std::fs::create_dir_all(left.join("shared").join("made").join("deep")).unwrap();
    std::fs::create_dir_all(right.join("Shared")).unwrap();
    app.open_folder(cx, Side::Left, &left);
    app.open_folder(cx, Side::Right, &right);

    app.click(cx, "left-row-shared");
    app.press(cx, &key("shift-b"));
    assert!(files(&app, cx, |f, _| f.browsing_together()));
    assert!(app.label(cx, "files-message").unwrap().starts_with("Browsing together is on"));

    // Into a folder: the other side opens the folder of the same name (whatever its case).
    app.press(cx, "enter");
    wait_listed(&app, cx, Side::Left, &left.join("shared"));
    wait_listed(&app, cx, Side::Right, &right.join("Shared"));
    // And out again.
    app.press(cx, "backspace");
    wait_listed(&app, cx, Side::Left, &left);
    wait_listed(&app, cx, Side::Right, &right);
    assert!(files(&app, cx, |f, _| f.browsing_together()));

    // A folder the other side does not have: it asks, and creating it goes on together.
    app.click(cx, "left-row-shared");
    app.press(cx, "enter");
    wait_listed(&app, cx, Side::Left, &left.join("shared"));
    wait_listed(&app, cx, Side::Right, &right.join("Shared"));
    app.click(cx, "left-row-made");
    app.press(cx, "enter");
    wait_listed(&app, cx, Side::Left, &left.join("shared").join("made"));
    app.wait(cx, "the question", |window, _| window.try_find("confirm-text").is_some());
    assert!(!right.join("Shared").join("made").exists(), "nothing is created before the answer");
    app.click(cx, "ok");
    wait_listed(&app, cx, Side::Right, &right.join("Shared").join("made"));
    assert!(right.join("Shared").join("made").is_dir());
    assert!(files(&app, cx, |f, _| f.browsing_together()));
    // A folder that cannot be created (a file has its name): it says why and switches itself off.
    std::fs::write(right.join("Shared").join("made").join("deep"), b"a file").unwrap();
    app.click(cx, "left-row-deep");
    app.press(cx, "enter");
    app.wait(cx, "the question", |window, _| window.try_find("confirm-text").is_some());
    app.click(cx, "ok");
    app.wait(cx, "browsing together to switch itself off", |_, cx| {
        !app.shell.read(cx).files.read(cx).browsing_together()
    });
    assert!(app.label(cx, "files-message").unwrap().contains("“deep” could not be created on the right side"));
    assert_eq!(shown(&app, cx, Side::Right), at(&right.join("Shared").join("made")));
    app.open_folder(cx, Side::Left, &left.join("shared"));
    app.open_folder(cx, Side::Right, &right.join("Shared"));
    app.click(cx, "browse-together");

    // Not creating it switches browsing together off and says so.
    app.click(cx, "left-row-only-left");
    app.press(cx, "enter");
    wait_listed(&app, cx, Side::Left, &left.join("shared").join("only-left"));
    app.wait(cx, "the question", |window, _| window.try_find("confirm-text").is_some());
    app.press(cx, "escape");
    assert!(!right.join("Shared").join("only-left").exists());
    app.wait(cx, "browsing together to switch itself off", |_, cx| {
        !app.shell.read(cx).files.read(cx).browsing_together()
    });
    assert_eq!(
        app.label(cx, "files-message").as_deref(),
        Some(
            "Browsing together was switched off: the right side has no folder called “only-left”. Both sides stay where they are."
        )
    );
    assert_eq!(shown(&app, cx, Side::Right), at(&right.join("Shared")));
    // Off means off: going up on one side leaves the other alone.
    app.press(cx, "backspace");
    wait_listed(&app, cx, Side::Left, &left.join("shared"));
    assert_eq!(shown(&app, cx, Side::Right), at(&right.join("Shared")));
    // The checkbox turns it on too.
    app.click(cx, "browse-together");
    assert!(files(&app, cx, |f, _| f.browsing_together()));
    app.finish(cx);
}

#[gpui_kit::test]
async fn only_files_of_this_computer_can_be_revealed(cx: &mut TestAppContext) {
    use crate::files::pane::path_on_this_computer;
    use crate::files::table::REVEAL_LABEL;
    let app = TestApp::start(cx).await;
    let dir = app.folder("work");
    std::fs::write(dir.join("a.txt"), b"a").unwrap();
    let saved = ls_config::Remote {
        name: "disk".into(),
        kind: ls_config::RemoteKind::Local { path: dir.to_string_lossy().into_owned() },
        max_connections: 0,
    };
    app.with(cx, |_, cx| {
        crate::bridge::Shared::get(cx).update(cx, |s, cx| {
            let mut remotes = s.remotes.clone();
            remotes.upsert(saved).unwrap();
            s.save_remotes(remotes, cx).unwrap();
        });
        let file = ls_vfs::VPath::parse("a.txt").unwrap();
        assert_eq!(path_on_this_computer(&at(&dir.join("a.txt")), cx), Some(dir.join("a.txt")));
        // A folder of this computer that was saved as a remote counts; anything else does not.
        assert_eq!(path_on_this_computer(&Location::new("disk", file.clone()), cx), Some(dir.join("a.txt")));
        assert_eq!(path_on_this_computer(&Location::new("elsewhere", file), cx), None);
    });
    app.open_folder(cx, Side::Left, &dir);
    app.click(cx, "left-row-a.txt");
    app.press(cx, "shift-f10");
    assert!(app.with(cx, |window, _| !window.find_all_by_label(REVEAL_LABEL).is_empty()));
    app.finish(cx);
}

#[gpui_kit::test]
async fn comparing_marks_the_rows_that_differ_in_words(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    let (left, right) = (app.folder("left"), app.folder("right"));
    let old = SystemTime::now() - Duration::from_secs(86_400);
    let new = SystemTime::now() - Duration::from_secs(3_600);
    let write = |dir: &Path, name: &str, bytes: &[u8], time: SystemTime| {
        std::fs::write(dir.join(name), bytes).unwrap();
        std::fs::File::options().write(true).open(dir.join(name)).unwrap().set_modified(time).unwrap();
    };
    for (name, l, r) in [
        ("same.txt", Some((&b"12345"[..], old)), Some((&b"12345"[..], old))),
        ("changed.txt", Some((&b"newer"[..], new)), Some((&b"older"[..], old))),
        ("size.txt", Some((&b"12345"[..], old)), Some((&b"123456789"[..], old))),
        ("only-left.txt", Some((&b"x"[..], old)), None),
        ("only-right.txt", None, Some((&b"x"[..], old))),
    ] {
        if let Some((bytes, time)) = l {
            write(&left, name, bytes, time);
        }
        if let Some((bytes, time)) = r {
            write(&right, name, bytes, time);
        }
    }
    app.open_folder(cx, Side::Left, &left);
    app.open_folder(cx, Side::Right, &right);
    let mark = |app: &TestApp, cx: &mut TestAppContext, side: Side, name: &str| {
        files(app, cx, |f, cx| f.pane(side).read(cx).mark_of(name, cx))
    };
    assert_eq!(mark(&app, cx, Side::Left, "only-left.txt"), None, "nothing is marked until it is asked for");

    app.click(cx, "left-row-same.txt");
    app.press(cx, &key("shift-d"));
    assert!(files(&app, cx, |f, _| f.comparing()));
    assert_eq!(mark(&app, cx, Side::Left, "same.txt"), None);
    assert_eq!(mark(&app, cx, Side::Left, "changed.txt"), Some(Mark::Newer));
    assert_eq!(mark(&app, cx, Side::Right, "changed.txt"), Some(Mark::Older));
    assert_eq!(mark(&app, cx, Side::Left, "size.txt"), Some(Mark::SizeDiffers));
    assert_eq!(mark(&app, cx, Side::Left, "only-left.txt"), Some(Mark::OnlyHere));
    assert_eq!(mark(&app, cx, Side::Right, "only-right.txt"), Some(Mark::OnlyHere));
    // The mark is in the row's name for a screen reader, not only a colour.
    let rows: Vec<String> =
        app.with(cx, |window, _| window.elements().iter().filter_map(|e| e.label().map(|l| l.to_string())).collect());
    for wanted in ["only-left.txt, file, only here", "changed.txt, file, newer here", "size.txt, file, size differs"] {
        assert!(rows.iter().any(|r| r.starts_with(wanted)), "no row is called “{wanted}…”");
    }

    // The marks follow what the panes show: after a copy the file is on both sides.
    app.click(cx, "left-row-only-left.txt");
    app.press(cx, "f5");
    app.wait(cx, "the copy", |_, _| right.join("only-left.txt").exists());
    app.wait(cx, "the mark to go away", |_, cx| {
        let pane = app.shell.read(cx).files.read(cx).pane(Side::Left).read(cx);
        !pane.is_loading() && pane.mark_of("only-left.txt", cx).is_none() && pane.mark_of("size.txt", cx).is_some()
    });
    // Off again with the checkbox.
    app.click(cx, "compare-folders");
    assert!(!files(&app, cx, |f, _| f.comparing()));
    assert_eq!(mark(&app, cx, Side::Left, "changed.txt"), None);
    app.finish(cx);
}

fn engine_order(app: &TestApp) -> Vec<JobId> {
    app.core
        .rt
        .block_on(app.core.session.jobs())
        .unwrap()
        .iter()
        .filter(|j| !j.state.is_finished())
        .map(|j| j.id)
        .collect()
}

fn drawn_order(cx: &mut TestAppContext) -> Vec<JobId> {
    let queue = cx.update(|cx| SharedQueue::get(cx));
    queue.read_with(cx, |q, _| q.state.jobs().filter(|j| !j.state.is_finished()).map(|j| j.id).collect())
}

#[gpui_kit::test]
async fn jobs_are_reordered_limited_and_inspected_while_they_wait(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    let (src, dst) = (app.folder("new"), app.folder("old"));
    // Three copies that each stop at a question, so they stay in the queue.
    let mut ids = vec![];
    for name in ["a.txt", "b.txt", "c.txt"] {
        std::fs::write(src.join(name), b"the new version").unwrap();
        std::fs::write(dst.join(name), b"old").unwrap();
        let spec = JobSpec::copy(vec![at(&src.join(name))], Dest::Into(at(&dst)));
        ids.push(app.core.rt.block_on(app.core.session.submit(spec)).unwrap());
    }
    app.wait(cx, "the three jobs", |_, cx| SharedQueue::get(cx).read(cx).state.jobs().count() == 3);
    // Their questions open as dialogs; Escape leaves each question for later.
    app.wait(cx, "a question", |_, cx| !SharedQueue::get(cx).read(cx).state.questions().is_empty());
    let mut quiet = 0;
    let mut escapes = 0;
    while quiet < 20 {
        app.frame(cx);
        if app.with(cx, gpui_kit::component::WindowExt::has_active_dialog) {
            if escapes < 12 {
                app.press(cx, "escape");
                escapes += 1;
            } else {
                panic!("Escape does not put the question dialogs away");
            }
            quiet = 0;
        } else {
            std::thread::sleep(Duration::from_millis(25));
            quiet += 1;
        }
    }
    assert_eq!(escapes, 3, "one Escape for each question, without a pointer");
    assert_eq!(engine_order(&app), ids, "the queue starts in the order the jobs were added");
    assert_eq!(drawn_order(cx), ids, "and is drawn in that order");

    app.press(cx, &key("2"));
    app.click(cx, &format!("job-row-{}", ids[0]));
    // Alt+Down: one place later.
    app.press(cx, "alt-down");
    let want = vec![ids[1], ids[0], ids[2]];
    assert_eq!(drawn_order(cx), want, "the list follows at once");
    app.wait(cx, "the engine to have the new order", |_, _| engine_order(&app) == want);
    // Again: now it is last, and a third press says so and changes nothing.
    app.press(cx, "alt-down");
    let want = vec![ids[1], ids[2], ids[0]];
    app.wait(cx, "the job to be last", |_, _| engine_order(&app) == want);
    app.press(cx, "alt-down");
    app.frame(cx);
    assert_eq!(engine_order(&app), want);
    // The button moves it back up.
    app.wait(cx, "the list to be read again", |_, cx| {
        SharedQueue::get(cx).read(cx).state.jobs().map(|j| j.id).collect::<Vec<_>>() == want
    });
    app.click(cx, "job-move-up");
    let want = vec![ids[1], ids[0], ids[2]];
    app.wait(cx, "the job to be second", |_, _| engine_order(&app) == want);
    app.wait(cx, "the list to follow", |_, cx| {
        SharedQueue::get(cx).read(cx).state.jobs().map(|j| j.id).collect::<Vec<_>>() == want
    });

    // L: the limit of the selected job, applied through the engine.
    app.press(cx, "l");
    assert!(app.has(cx, "prompt-ok"));
    app.type_text(cx, "fast");
    app.press(cx, "enter");
    assert!(app.has(cx, "prompt-ok"), "what is not a speed is refused and the prompt stays");
    app.press(cx, &key("a"));
    app.type_text(cx, "500k");
    app.press(cx, "enter");
    app.wait(cx, "the engine to have the limit", |_, _| {
        app.core
            .rt
            .block_on(app.core.session.jobs())
            .unwrap()
            .iter()
            .any(|j| j.id == ids[0] && j.spec.options.limit_bps == 512_000)
    });

    // Shift+L: the limits for everything, saved and applied at once.
    app.press(cx, "shift-l");
    assert!(app.focused(cx, "limits-down"));
    app.type_text(cx, "2M");
    app.press(cx, "enter");
    app.wait(cx, "the limit to be saved", |_, _| {
        ls_config::Settings::load(&app.core.paths).unwrap().transfers.limit_down_bps == 2 << 20
    });
    assert!(!app.has(cx, "limits-ok"));

    // I: the detail view of the selected job.
    app.wait(cx, "the list to show the job's limit", |_, cx| {
        SharedQueue::get(cx).read(cx).state.job(ids[0]).is_some_and(|j| j.spec.options.limit_bps == 512_000)
    });
    app.press(cx, "i");
    app.wait(cx, "the detail view", |window, _| window.try_find("inspect-close").is_some());
    app.wait(cx, "the files of the job", |window, _| {
        window.elements().iter().any(|e| e.label().is_some_and(|l| l.starts_with("a.txt: ")))
    });
    let lines: Vec<String> = app.with(cx, |window, _| {
        (0..12)
            .filter_map(|n| window.try_find(format!("inspect-line-{n}")).and_then(|e| e.label().map(|l| l.to_string())))
            .collect()
    });
    assert!(lines[0].starts_with("Copy, "), "{lines:#?}");
    assert!(
        lines.contains(
            &"Speed limit of this job: 500.0 KiB/s. Limits for everything: download 2.0 MiB/s, upload no limit."
                .to_string()
        ),
        "{lines:#?}"
    );
    assert!(
        lines.iter().any(|l| l.starts_with("No speed has been measured") || l.starts_with("Speed over the last")),
        "{lines:#?}"
    );
    assert!(lines.iter().any(|l| l == "Files (1 of 1 listed):"), "{lines:#?}");
    assert!(app.focused(cx, "inspect-close"));
    app.press(cx, "escape");
    assert!(!app.has(cx, "inspect-close"));

    for id in ids {
        app.core.rt.block_on(app.core.session.call(ls_ipc::Command::Cancel { id })).unwrap();
    }
    app.finish(cx);
}

#[gpui_kit::test]
async fn the_detail_view_of_a_finished_copy_says_how_it_went(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    let (src, dst) = (app.folder("from"), app.folder("to"));
    std::fs::write(src.join("reel.bin"), vec![7u8; 300_000]).unwrap();
    let spec = JobSpec::copy(vec![at(&src.join("reel.bin"))], Dest::Into(at(&dst)));
    let id = app.core.rt.block_on(app.core.session.submit(spec)).unwrap();
    app.wait(cx, "the copy to finish", |_, cx| {
        SharedQueue::get(cx).read(cx).state.job(id).is_some_and(|j| j.state.is_finished())
    });
    app.press(cx, &key("2"));
    app.click(cx, &format!("job-row-{id}"));
    app.click(cx, "job-inspect");
    app.wait(cx, "the outcome of the file", |window, _| {
        window.elements().iter().any(|e| e.label().is_some_and(|l| l.starts_with("Checked after the transfer")))
    });
    let lines: Vec<String> = app.with(cx, |window, _| {
        (0..20)
            .filter_map(|n| window.try_find(format!("inspect-line-{n}")).and_then(|e| e.label().map(|l| l.to_string())))
            .collect()
    });
    assert_eq!(lines[0], "Copy, done");
    assert!(lines.iter().any(|l| l == "reel.bin: done, 293.0 KiB of 293.0 KiB (100%)"), "{lines:#?}");
    assert!(lines.iter().any(|l| l.starts_with("Transport used: ")), "{lines:#?}");
    assert!(lines.iter().any(|l| l.starts_with("Took ")), "{lines:#?}");
    app.press(cx, "escape");
    app.finish(cx);
}

#[gpui_kit::test]
async fn downloads_are_grouped_with_counts_and_groups_fold_away(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    let dir = app.folder("downloads");
    // Failed downloads have taller rows, which would push other groups out of view.
    let (_server, address) = app.silent_server();
    let mut ids = vec![];
    for name in ["film.mkv", "clip.MP4", "song.mp3", "thing"] {
        let url = UrlSource { url: format!("http://{address}/{name}?k=1"), ..Default::default() };
        ids.push(app.core.rt.block_on(app.core.session.submit(JobSpec::download(url, at(&dir)))).unwrap());
    }
    app.wait(cx, "the four downloads", |_, cx| SharedQueue::get(cx).read(cx).state.jobs().count() == 4);
    app.press(cx, &key("3"));
    assert_eq!(
        app.label(cx, "download-grouping").as_deref(),
        Some("Groups of the downloads: One list. Press for By type.")
    );
    assert!(!app.has(cx, "group-type-video"));

    // By type: the categories of the settings, with counts.
    app.click(cx, "download-grouping");
    assert_eq!(app.label(cx, "group-type-video").as_deref(), Some("Video (2), shown. Press to fold away."));
    assert!(app.label(cx, "group-type-audio").unwrap().starts_with("Audio (1)"));
    assert!(app.label(cx, "group-type-").unwrap().starts_with("Other (1)"));
    assert!(!app.has(cx, "group-type-documents"), "a category without downloads has no heading");
    // Folding a group away hides its rows and takes them out of the keyboard's way.
    assert!(app.has(cx, &format!("job-row-{}", ids[0])));
    app.click(cx, "group-type-video");
    assert_eq!(app.label(cx, "group-type-video").as_deref(), Some("Video (2), folded away. Press to show."));
    assert!(!app.has(cx, &format!("job-row-{}", ids[0])) && !app.has(cx, &format!("job-row-{}", ids[1])));
    assert!(app.has(cx, &format!("job-row-{}", ids[2])));
    let rows: Vec<String> = app.with(cx, |window, _| {
        window
            .find_all_by_role(gpui_kit::Role::ListItem)
            .iter()
            .map(|e| format!("{:?}", e.path().last()))
            .filter(|id| id.contains("job-row-"))
            .collect()
    });
    assert_eq!(rows.len(), 2, "two rows are left: {rows:?}");
    app.click(cx, "group-type-video");
    assert!(app.has(cx, &format!("job-row-{}", ids[0])));

    // G: by status. Every download is in exactly one group.
    app.click(cx, &format!("job-row-{}", ids[2]));
    app.press(cx, "g");
    assert!(app.label(cx, "download-grouping").unwrap().starts_with("Groups of the downloads: By status."));
    let total: usize = app.with(cx, |window, _| {
        window
            .elements()
            .iter()
            .filter(|e| e.path().last().is_some_and(|id| format!("{id:?}").contains("group-state-")))
            .filter_map(|e| e.label().map(|l| l.to_string()))
            .filter_map(|l| l.split_once('(')?.1.split_once(')')?.0.parse::<usize>().ok())
            .sum()
    });
    assert_eq!(total, 4);
    app.press(cx, "g");
    assert!(!app.has(cx, "group-type-video"));
    for id in ids {
        let _ = app.core.rt.block_on(app.core.session.call(ls_ipc::Command::Cancel { id }));
    }
    app.finish(cx);
}

#[gpui_kit::test]
async fn share_links_of_the_session_are_listed_with_their_expiry(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    // Nothing made yet: the list says so.
    app.click(cx, "share-links");
    assert!(app.label(cx, "links-help").unwrap().starts_with("No link has been made since the app started."));
    app.press(cx, "escape");
    assert!(!app.has(cx, "links-close"));

    let now = crate::files::extras::now_ms();
    app.with(cx, |window, cx| {
        crate::files::extras::add_shared_link(
            crate::files::extras::SharedLink {
                name: "reel.mov".into(),
                at: "media:masters/reel.mov".into(),
                link: "https://storage.example.test/reel.mov?signature=abc".into(),
                expires_ms: now + 24 * 3_600_000,
            },
            window,
            cx,
        )
    });
    app.frame(cx);
    assert_eq!(app.label(cx, "link-0-name").as_deref(), Some("reel.mov (just made)"));
    let expiry = app.label(cx, "link-0-expiry").unwrap();
    assert!(expiry.starts_with("Expires ") && expiry.ends_with("(in about 24 hours)"), "{expiry}");
    assert_eq!(app.label(cx, "link-0-copy").as_deref(), Some("Copy the link to reel.mov"));
    assert!(app.focused(cx, "links-close"));
    app.click(cx, "link-0-copy");
    assert_eq!(app.label(cx, "link-0-copied").as_deref(), Some("Copied."));
    let copied = cx.update(|cx| cx.read_from_clipboard().and_then(|c| c.text()));
    assert_eq!(copied.as_deref(), Some("https://storage.example.test/reel.mov?signature=abc"));
    app.press(cx, "escape");
    // It is still listed when the list is opened again, without "just made".
    app.click(cx, "share-links");
    assert_eq!(app.label(cx, "link-0-name").as_deref(), Some("reel.mov"));
    assert!(app.has(cx, "link-0-expiry"));
    app.press(cx, "escape");
    app.finish(cx);
}

// ----- view and edit a file of a remote (VFS-2) -------------------------------

#[gpui_kit::test]
async fn a_file_of_a_remote_is_edited_here_and_uploaded_after_a_save(cx: &mut TestAppContext) {
    use crate::files::edit::Phase;
    let app = TestApp::start(cx).await;
    let server = app.folder("server");
    std::fs::write(server.join("page.html"), b"<p>old</p>").unwrap();
    std::fs::create_dir(server.join("assets")).unwrap();
    let remotes = ls_config::Remotes {
        version: 1,
        list: vec![ls_config::Remote {
            name: "media".into(),
            kind: ls_config::RemoteKind::Local { path: server.to_string_lossy().into_owned() },
            max_connections: 0,
        }],
        rejected: vec![],
    };
    cx.update(|cx| crate::bridge::Shared::get(cx).update(cx, |s, cx| s.save_remotes(remotes, cx))).unwrap();
    let pane = app.shell.read_with(cx, |shell, cx| shell.files.read(cx).pane(Side::Right).clone());
    let top = Location::new("media", ls_vfs::VPath::root());
    app.with(cx, |window, cx| pane.update(cx, |pane, cx| pane.navigate(top.clone(), window, cx)));
    app.wait(cx, "the remote to be listed", |_, cx| pane.read(cx).names(cx) == ["assets", "page.html"]);
    let file = top.join("page.html").unwrap();
    let edits = app.shell.read_with(cx, |shell, _| shell.edits.clone());
    let phase = |cx: &mut TestAppContext| edits.read_with(cx, |e, _| e.phase_of(&file));
    // Two looks: a copy is asked about once it has stopped changing.
    let look = |cx: &mut TestAppContext| {
        for _ in 0..2 {
            app.with(cx, |window, cx| edits.update(cx, |e, cx| e.check(window, cx)));
        }
    };

    // The menu has the entry; a folder is not opened.
    app.click(cx, "right-row-assets");
    app.press(cx, "shift-f10");
    assert!(app.with(cx, |window, _| !window.find_all_by_label("View / Edit").is_empty()));
    app.press(cx, "escape");
    app.press(cx, "f4");
    assert_eq!(phase(cx), None);

    // F4 on the file: it is fetched into the cache and opened in its program.
    app.click(cx, "right-row-page.html");
    app.press(cx, "f4");
    app.wait(cx, "the file to be fetched and opened", |_, cx| edits.read(cx).phase_of(&file) == Some(Phase::Watching));
    let copy = edits.read_with(cx, |e, _| e.copy_of(&file).unwrap().to_path_buf());
    assert!(copy.starts_with(app.core.paths.edit_cache_dir()) && copy.ends_with("page.html"), "{copy:?}");
    assert_eq!(std::fs::read(&copy).unwrap(), b"<p>old</p>");
    assert_eq!(cx.opened_path().as_deref(), Some(copy.as_path()));

    // Nothing was saved: nothing is asked.
    look(cx);
    assert!(!app.has(cx, "edit-upload"));

    // Saved: the question comes with the keyboard on Upload; Enter uploads.
    std::fs::write(&copy, b"<p>new and longer</p>").unwrap();
    look(cx);
    app.wait(cx, "the question after a save", |window, _| window.try_find("edit-upload").is_some());
    assert_eq!(app.label(cx, "edit-text-1").as_deref(), Some("Upload it to media? It replaces the file there."));
    assert!(app.focused(cx, "edit-upload"));
    app.press(cx, "enter");
    app.wait(cx, "the upload", |_, _| std::fs::read(server.join("page.html")).unwrap() == b"<p>new and longer</p>");
    app.wait(cx, "the file to be watched again", |_, cx| {
        edits.read(cx).phase_of(&file) == Some(Phase::Watching) && edits.read(cx).knows_remote(&file)
    });
    look(cx);
    assert!(!app.has(cx, "edit-upload"), "what was uploaded is not asked about again");

    // Someone else changed the file on the remote, and it is saved here too: the
    // question says so, and Enter is on the answer that replaces nothing.
    std::fs::write(server.join("page.html"), b"<p>theirs</p>").unwrap();
    std::fs::write(&copy, b"<p>mine</p>").unwrap();
    look(cx);
    app.wait(cx, "the question with the warning", |window, _| window.try_find("edit-upload").is_some());
    let warning = app.label(cx, "edit-text-1").unwrap();
    assert!(warning.contains("has also changed since you opened it"), "{warning}");
    assert!(app.focused(cx, "edit-keep"));
    app.press(cx, "enter");
    assert!(!app.has(cx, "edit-upload"));
    assert_eq!(phase(cx), Some(Phase::Watching));
    look(cx);
    assert!(!app.has(cx, "edit-upload"), "declined: not asked again until the next save");
    assert_eq!(std::fs::read(server.join("page.html")).unwrap(), b"<p>theirs</p>");

    // Saved once more, uploaded with "Finish editing": the copy goes and the watching stops.
    std::fs::write(&copy, b"<p>mine, final</p>").unwrap();
    look(cx);
    app.wait(cx, "the question", |window, _| window.try_find("edit-upload").is_some());
    app.click(cx, "edit-finish");
    app.click(cx, "edit-upload");
    app.wait(cx, "the last upload", |_, cx| edits.read(cx).phase_of(&file).is_none());
    assert_eq!(std::fs::read(server.join("page.html")).unwrap(), b"<p>mine, final</p>");
    assert!(!copy.exists(), "the copy was removed");
    app.finish(cx);
}
