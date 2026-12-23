//! Tests that drive the real window against the real engine and local files.
//!
//! Everything lives in a temporary folder: configuration, journal, and the
//! files that are listed and copied. Credentials go to an in-memory store.

use crate::bridge::{Core, Shared, Started};
use crate::files::table::Side;
use crate::shell::{Page, Shell};
use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, App, AppContext as _, Entity, TestAppContext, Window};
use ls_backends::LocalBackend;
use ls_config::{Appearance, Paths};
use ls_engine::Location;
use std::path::Path;
use std::time::Duration;

/// The key held for shortcuts: Command on a Mac, Ctrl elsewhere.
const MODIFIER: &str = if cfg!(target_os = "macos") { "cmd" } else { "ctrl" };

pub struct TestApp {
    pub window: AnyWindowHandle,
    pub shell: Entity<Shell>,
    pub core: Core,
    pub home: tempfile::TempDir,
}

impl TestApp {
    pub async fn start(cx: &mut TestAppContext) -> Self {
        static ENV: std::sync::Once = std::sync::Once::new();
        // SAFETY: set once, before any test reads it; every test wants the same value.
        ENV.call_once(|| unsafe { std::env::set_var("LSYNC_SECRETS", "memory") });
        // The engine works on its own threads; the test waits for it in real time.
        cx.executor().allow_parking();
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::under(home.path().join("lsync-home"));
        let Ok(Started::Owner(core, channels)) = Core::start(paths, false) else {
            panic!("a fresh configuration folder must not be owned by another process");
        };
        let core = *core;
        let task = cx.update(|cx| {
            gpui_kit::init(cx);
            crate::files::init(cx);
            cx.set_global(core.clone());
            crate::open_main_window(channels, None, cx)
        });
        let (window, shell) = task.await.unwrap();
        let app = Self { window, shell, core, home };
        app.frame(cx);
        app
    }

    /// Run something with the window, after drawing it.
    pub fn with<R>(&self, cx: &mut TestAppContext, f: impl FnOnce(&mut Window, &mut App) -> R) -> R {
        cx.update_window(self.window, |_, window, cx| {
            window.render_frame(cx);
            f(window, cx)
        })
        .unwrap()
    }

    pub fn frame(&self, cx: &mut TestAppContext) {
        cx.run_until_parked();
        self.with(cx, |_, _| ());
    }

    /// Wait (in real time) until `done` says so; the engine answers from other threads.
    pub fn wait(&self, cx: &mut TestAppContext, what: &str, mut done: impl FnMut(&mut Window, &mut App) -> bool) {
        for _ in 0..1500 {
            cx.run_until_parked();
            if self.with(cx, &mut done) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("timed out waiting for {what}");
    }

    pub fn click(&self, cx: &mut TestAppContext, id: &str) {
        let name = gpui_kit::ElementId::Name(gpui_kit::SharedString::from(id.to_string()));
        // The sidebar registers its entries as a child of the id they were given,
        // numbered by group: the pages are the first group, About the second.
        let id = if id.starts_with("nav-") {
            let group = if id == "nav-about" { "1-0" } else { "0-0" };
            gpui_kit::ElementId::NamedChild(std::sync::Arc::new(name), group.into())
        } else {
            name
        };
        self.with(cx, |window, cx| window.click(id, cx));
        self.frame(cx);
    }

    pub fn press(&self, cx: &mut TestAppContext, key: &str) {
        self.with(cx, |window, cx| window.press(key, cx));
        self.frame(cx);
    }

    pub fn type_text(&self, cx: &mut TestAppContext, text: &str) {
        self.with(cx, |window, cx| window.input(text, cx));
        self.frame(cx);
    }

    /// Does the element with this id have the keyboard?
    pub fn focused(&self, cx: &mut TestAppContext, id: &str) -> bool {
        let id = gpui_kit::SharedString::from(id.to_string());
        self.with(cx, |window, _| window.try_find(id).is_some_and(|e| e.focused() == Some(true)))
    }

    /// Press Tab until the element with this id has the keyboard (UI-17 tests use no pointer).
    pub fn tab_to(&self, cx: &mut TestAppContext, id: &str) {
        for _ in 0..80 {
            if self.focused(cx, id) {
                return;
            }
            self.press(cx, "tab");
        }
        panic!("Tab never reached {id}");
    }

    /// The accessible name of the element with this id.
    pub fn label(&self, cx: &mut TestAppContext, id: &str) -> Option<String> {
        let id = gpui_kit::SharedString::from(id.to_string());
        self.with(cx, |window, _| window.try_find(id).and_then(|e| e.label().map(|l| l.to_string())))
    }

    pub fn has(&self, cx: &mut TestAppContext, id: &str) -> bool {
        let id = gpui_kit::SharedString::from(id.to_string());
        self.with(cx, |window, _| window.try_find(id).is_some())
    }

    /// A server on this computer that takes connections and never answers, and its address: a download
    /// from it stays as it is while the test looks. (A refused connection is no substitute. It fails
    /// after two seconds on Windows, but at once on Linux.)
    pub fn silent_server(&self) -> (std::net::TcpListener, std::net::SocketAddr) {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = server.local_addr().unwrap();
        (server, address)
    }

    /// A new empty folder inside the test's temporary folder.
    pub fn folder(&self, name: &str) -> std::path::PathBuf {
        let p = self.home.path().join(name);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    /// Show `folder` in one pane and wait until it has been read.
    pub fn open_folder(&self, cx: &mut TestAppContext, side: Side, folder: &Path) {
        let location = Location::local(LocalBackend::vpath_for(folder).unwrap());
        let pane = self.shell.read_with(cx, |shell, cx| shell.files.read(cx).pane(side).clone());
        self.with(cx, |window, cx| pane.update(cx, |pane, cx| pane.navigate(location, window, cx)));
        self.wait(cx, "the folder to be read", |_, cx| {
            let pane = pane.read(cx);
            assert_eq!(pane.error(), None);
            !pane.is_loading()
        });
    }

    pub fn names(&self, cx: &mut TestAppContext, side: Side) -> Vec<String> {
        self.shell.read_with(cx, |shell, cx| shell.files.read(cx).pane(side).read(cx).names(cx))
    }

    pub fn selected(&self, cx: &mut TestAppContext, side: Side) -> Vec<String> {
        self.shell.read_with(cx, |shell, cx| shell.files.read(cx).pane(side).read(cx).selected_names(cx))
    }

    /// Stop the engine so the temporary folder can be removed.
    pub fn finish(self, cx: &mut TestAppContext) {
        let stopped = self.core.shutdown();
        let _ = self.core.rt.block_on(stopped);
        cx.run_until_parked();
    }
}

#[gpui_kit::test]
async fn sidebar_navigation_switches_the_page(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    assert_eq!(app.shell.read_with(cx, |s, _| s.page()), Page::Files);
    assert!(app.has(cx, "files-page"));
    assert!(app.has(cx, "status-transfers") && app.has(cx, "status-speed") && app.has(cx, "status-limit"));

    app.click(cx, "nav-queue");
    assert_eq!(app.shell.read_with(cx, |s, _| s.page()), Page::Queue);
    assert!(app.has(cx, "queue-summary"));
    assert!(!app.has(cx, "files-page"));

    app.click(cx, "nav-sync");
    assert_eq!(app.shell.read_with(cx, |s, _| s.page()), Page::Sync);
    assert!(app.has(cx, "sync-new") && app.has(cx, "sync-empty"));

    for page in Page::ALL {
        app.click(cx, page.nav_id());
        assert_eq!(app.shell.read_with(cx, |s, _| s.page()), page, "clicking {}", page.nav_id());
    }
    app.finish(cx);
}

#[gpui_kit::test]
async fn appearance_setting_switches_the_theme(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    let mode = |cx: &mut TestAppContext| cx.update(|cx| cx.global::<Theme>().mode);
    // The test platform reports a light system appearance.
    assert_eq!(mode(cx), ThemeMode::Light);

    let set = |cx: &mut TestAppContext, appearance: Appearance| {
        cx.update(|cx| Shared::get(cx).update(cx, |s, cx| s.update_settings(cx, |s| s.ui.appearance = appearance)))
            .unwrap();
    };
    set(cx, Appearance::Dark);
    assert_eq!(mode(cx), ThemeMode::Dark);
    // It is saved, so the next start and other processes see it (UI-21).
    let saved = ls_config::Settings::load(&app.core.paths).unwrap();
    assert_eq!(saved.ui.appearance, Appearance::Dark);

    set(cx, Appearance::Light);
    assert_eq!(mode(cx), ThemeMode::Light);
    set(cx, Appearance::Dark);
    set(cx, Appearance::System);
    assert_eq!(mode(cx), ThemeMode::Light, "System follows the operating system again");

    // UI-22: another process changed the file and said so.
    let mut other = ls_config::Settings::load(&app.core.paths).unwrap();
    other.ui.appearance = Appearance::Dark;
    other.save(&app.core.paths).unwrap();
    cx.update(|cx| Shared::get(cx).update(cx, |s, cx| s.reload(cx)));
    assert_eq!(mode(cx), ThemeMode::Dark);
    app.finish(cx);
}

#[gpui_kit::test]
async fn a_pane_lists_a_real_folder(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    let dir = app.folder("listing");
    std::fs::create_dir(dir.join("rushes")).unwrap();
    std::fs::write(dir.join("take10.mov"), vec![0u8; 2048]).unwrap();
    std::fs::write(dir.join("take2.mov"), b"x").unwrap();
    std::fs::write(dir.join(".hidden"), b"x").unwrap();

    app.open_folder(cx, Side::Left, &dir);
    assert_eq!(app.names(cx, Side::Left), ["rushes", "take2.mov", "take10.mov"], "folders first, numbers in order");
    assert!(app.has(cx, "left-row-take2.mov"), "rows are drawn");
    let status = app.with(cx, |window, _| window.find("left-status").label().unwrap().to_string());
    assert_eq!(status, "3 items  ·  1 hidden");

    // Clicking selects; Ctrl adds; Shift takes the range.
    app.click(cx, "left-row-take2.mov");
    assert_eq!(app.selected(cx, Side::Left), ["take2.mov"]);
    app.with(cx, |window, cx| {
        window.click_with_modifiers("left-row-rushes", gpui_kit::Modifiers::secondary_key(cx), cx)
    });
    app.frame(cx);
    assert_eq!(app.selected(cx, Side::Left), ["rushes", "take2.mov"]);
    app.click(cx, "left-row-rushes");
    app.with(cx, |window, cx| window.click_with_modifiers("left-row-take10.mov", gpui_kit::Modifiers::shift(), cx));
    app.frame(cx);
    assert_eq!(app.selected(cx, Side::Left), ["rushes", "take2.mov", "take10.mov"]);

    // Type-ahead moves to the next name with that start.
    app.click(cx, "left-row-rushes");
    app.type_text(cx, "t");
    assert_eq!(app.selected(cx, Side::Left), ["take2.mov"]);

    // Enter opens the folder under the keyboard; Backspace goes back up.
    app.click(cx, "left-row-rushes");
    app.press(cx, "enter");
    app.wait(cx, "the subfolder", |_, cx| {
        let pane = app.shell.read(cx).files.read(cx).pane(Side::Left).read(cx);
        pane.location().name() == "rushes" && !pane.is_loading()
    });
    assert!(app.names(cx, Side::Left).is_empty());
    assert!(app.has(cx, "left-empty"));

    // A typed path that does not exist is reported in the pane, with a way to retry.
    let missing = dir.join("nope");
    app.click(cx, "left-path");
    app.press(cx, &format!("{}-a", MODIFIER));
    app.type_text(cx, &missing.to_string_lossy());
    app.press(cx, "enter");
    app.wait(cx, "the listing error", |_, cx| {
        app.shell.read(cx).files.read(cx).pane(Side::Left).read(cx).error().is_some()
    });
    assert!(app.has(cx, "left-retry"));

    // And one that does exist is shown.
    app.click(cx, "left-path");
    app.press(cx, &format!("{}-a", MODIFIER));
    app.type_text(cx, &dir.to_string_lossy());
    app.press(cx, "enter");
    app.wait(cx, "the typed folder", |_, cx| {
        let pane = app.shell.read(cx).files.read(cx).pane(Side::Left).read(cx);
        pane.error().is_none() && !pane.is_loading()
    });
    assert_eq!(app.names(cx, Side::Left).len(), 3);
    app.finish(cx);
}

#[gpui_kit::test]
async fn copying_between_panes_creates_the_file(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    let (src, dst) = (app.folder("from"), app.folder("to"));
    std::fs::write(src.join("one.txt"), b"first").unwrap();
    std::fs::write(src.join("two.txt"), b"second").unwrap();
    app.open_folder(cx, Side::Left, &src);
    app.open_folder(cx, Side::Right, &dst);
    assert!(app.names(cx, Side::Right).is_empty());

    // With the button.
    app.click(cx, "left-row-one.txt");
    app.click(cx, "left-copy");
    app.wait(cx, "one.txt to be copied", |_, _| dst.join("one.txt").exists());
    assert_eq!(std::fs::read(dst.join("one.txt")).unwrap(), b"first");
    assert!(src.join("one.txt").exists(), "a copy leaves the original");
    // The other side reads its folder again when the job finishes.
    app.wait(cx, "the right pane to show the copy", |_, cx| {
        app.shell.read(cx).files.read(cx).pane(Side::Right).read(cx).names(cx) == ["one.txt"]
    });

    // With the keyboard: F6 moves.
    app.click(cx, "left-row-two.txt");
    app.press(cx, "f6");
    app.wait(cx, "two.txt to be moved", |_, _| dst.join("two.txt").exists() && !src.join("two.txt").exists());
    app.wait(cx, "both panes to follow the move", |_, cx| {
        let files = app.shell.read(cx).files.read(cx);
        files.pane(Side::Left).read(cx).names(cx) == ["one.txt"]
            && files.pane(Side::Right).read(cx).names(cx) == ["one.txt", "two.txt"]
    });

    // The queue shows both jobs as finished.
    app.click(cx, "nav-queue");
    let summary = app.with(cx, |window, _| window.find("queue-summary").label().unwrap().to_string());
    assert!(summary.contains("2 finished"), "{summary}");

    // Remove one job, then clear the rest.
    let first = app.core.rt.block_on(app.core.session.jobs()).unwrap()[0].id;
    app.click(cx, &format!("job-{first}-remove"));
    let summary_has = |window: &mut Window, text: &str| {
        window.try_find("queue-summary").and_then(|s| s.label().map(|l| l.contains(text))).unwrap_or(false)
    };
    app.wait(cx, "the job to be removed", |window, _| summary_has(window, "1 finished"));
    app.click(cx, "clear-finished");
    app.wait(cx, "the list to be cleared", |window, _| summary_has(window, "0 finished"));
    assert!(app.core.rt.block_on(app.core.session.jobs()).unwrap().is_empty());
    app.finish(cx);
}

#[gpui_kit::test]
async fn the_settings_page_changes_the_theme_and_saves_typed_values(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    app.click(cx, "nav-settings");
    app.click(cx, "appearance-dark");
    assert_eq!(cx.update(|cx| cx.global::<Theme>().mode), ThemeMode::Dark, "applies at once");
    assert_eq!(ls_config::Settings::load(&app.core.paths).unwrap().ui.appearance, Appearance::Dark);
    app.click(cx, "appearance-light");
    assert_eq!(cx.update(|cx| cx.global::<Theme>().mode), ThemeMode::Light);

    // A typed value that is out of range is refused with the reason.
    let all = format!("{}-a", MODIFIER);
    app.click(cx, "connections");
    app.press(cx, &all);
    app.type_text(cx, "99");
    app.click(cx, "settings-save");
    let message = app.with(cx, |window, _| window.find("settings-message").label().unwrap().to_string());
    assert_eq!(message, "Connections per file must be a whole number from 1 to 32.");
    assert_eq!(ls_config::Settings::load(&app.core.paths).unwrap().transfers.max_connections_per_file, 16);

    app.click(cx, "connections");
    app.press(cx, &all);
    app.type_text(cx, "8");
    app.click(cx, "limit-down");
    app.type_text(cx, "2M");
    app.click(cx, "settings-save");
    let saved = ls_config::Settings::load(&app.core.paths).unwrap();
    assert_eq!(saved.transfers.max_connections_per_file, 8);
    assert_eq!(saved.transfers.limit_down_bps, 2 * 1024 * 1024);
    // The engine uses it without a restart, and the status bar says so.
    assert_eq!(app.core.engine.settings().limit_down_bps, 2 * 1024 * 1024);
    let limit = app.with(cx, |window, _| window.find("status-limit").label().unwrap().to_string());
    assert_eq!(limit, "Speed limit: down 2.0 MiB/s, up no limit");
    app.finish(cx);
}

#[gpui_kit::test]
async fn rename_new_folder_and_delete_work_from_the_keyboard(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    let dir = app.folder("work");
    std::fs::write(dir.join("draft.txt"), b"text").unwrap();
    app.open_folder(cx, Side::Left, &dir);
    let all = format!("{}-a", MODIFIER);

    // F2 renames through a job (a move to an exact name).
    app.click(cx, "left-row-draft.txt");
    app.press(cx, "f2");
    assert!(app.has(cx, "prompt-ok"), "the rename prompt is open");
    app.press(cx, &all);
    app.type_text(cx, "final.txt");
    app.press(cx, "enter");
    app.wait(cx, "the rename", |_, _| dir.join("final.txt").exists() && !dir.join("draft.txt").exists());
    app.wait(cx, "the pane to show the new name", |_, cx| {
        app.shell.read(cx).files.read(cx).pane(Side::Left).read(cx).names(cx) == ["final.txt"]
    });

    // A name with a slash is refused in the prompt, which stays open.
    app.click(cx, "left-new-folder");
    app.type_text(cx, "a/b");
    app.click(cx, "prompt-ok");
    assert!(app.has(cx, "prompt-ok"));
    app.press(cx, &all);
    app.type_text(cx, "cuts");
    app.click(cx, "prompt-ok");
    app.wait(cx, "the new folder", |_, _| dir.join("cuts").is_dir());
    app.wait(cx, "the pane to show the folder", |_, cx| {
        app.shell.read(cx).files.read(cx).pane(Side::Left).read(cx).names(cx) == ["cuts", "final.txt"]
    });

    // Shift+Del asks, saying it is permanent, and deletes only after "Delete permanently".
    app.click(cx, "left-row-final.txt");
    app.press(cx, "shift-delete");
    assert!(app.has(cx, "ok") && app.has(cx, "cancel"), "the confirmation is open");
    assert!(dir.join("final.txt").exists(), "nothing is deleted before the answer");
    app.click(cx, "cancel");
    app.frame(cx);
    assert!(dir.join("final.txt").exists());
    app.click(cx, "left-row-final.txt");
    app.press(cx, "shift-delete");
    app.click(cx, "ok");
    app.wait(cx, "the delete", |_, _| !dir.join("final.txt").exists());
    app.wait(cx, "the pane to drop the row", |_, cx| {
        app.shell.read(cx).files.read(cx).pane(Side::Left).read(cx).names(cx) == ["cuts"]
    });
    app.finish(cx);
}

#[gpui_kit::test]
async fn a_remote_is_added_tested_and_removed(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    let dir = app.folder("bookmarked");
    std::fs::write(dir.join("inside.txt"), b"x").unwrap();
    app.click(cx, "nav-remotes");
    assert!(app.has(cx, "remotes-empty"));

    app.click(cx, "remote-add");
    // Saving an empty form names what is missing.
    app.click(cx, "remote-save");
    assert!(app.has(cx, "remote-message"));
    assert!(ls_config::Remotes::load(&app.core.paths).unwrap().list.is_empty());

    app.click(cx, "remote-name");
    app.type_text(cx, "footage");
    app.click(cx, "kind-local");
    app.click(cx, "remote-path");
    app.type_text(cx, &dir.to_string_lossy());
    app.click(cx, "remote-test");
    app.wait(cx, "the connection test", |window, _| {
        window.try_find("remote-test-result").is_some_and(|r| r.label() != Some("Connecting…"))
    });
    let result = app.with(cx, |window, _| window.find("remote-test-result").label().unwrap().to_string());
    assert!(result.starts_with("Connected to ") && result.ends_with("1 item at the top."), "{result}");

    app.click(cx, "remote-save");
    let saved = ls_config::Remotes::load(&app.core.paths).unwrap();
    assert_eq!(saved.list.len(), 1);
    assert_eq!(saved.list[0].kind, ls_config::RemoteKind::Local { path: dir.to_string_lossy().into_owned() });
    assert!(app.has(cx, "remote-footage"), "the list shows it");

    // The Files page can browse it by name.
    app.click(cx, "nav-files");
    app.click(cx, "right-path");
    app.press(cx, &format!("{}-a", MODIFIER));
    app.type_text(cx, "footage:");
    app.press(cx, "enter");
    app.wait(cx, "the remote to be listed", |_, cx| {
        app.shell.read(cx).files.read(cx).pane(Side::Right).read(cx).names(cx) == ["inside.txt"]
    });

    // The × in the card's corner removes it without opening it in the editor.
    app.click(cx, "nav-remotes");
    if app.has(cx, "remote-close") {
        app.click(cx, "remote-close");
    }
    app.click(cx, "remote-footage-remove");
    assert!(!app.has(cx, "remote-remove"), "the card's × does not open the editor");
    app.click(cx, "ok");
    assert!(ls_config::Remotes::load(&app.core.paths).unwrap().list.is_empty());
    assert!(app.has(cx, "remotes-empty"));
    app.finish(cx);
}

#[gpui_kit::test]
async fn the_downloads_page_refuses_what_is_not_a_link(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    app.click(cx, "nav-downloads");
    app.click(cx, "download-add");
    let message = app.with(cx, |window, _| window.find("download-message").label().unwrap().to_string());
    assert_eq!(message, "Paste or type a link first.");
    app.click(cx, "download-url");
    app.type_text(cx, "ftp://example.invalid/file.zip");
    app.click(cx, "download-add");
    let message = app.with(cx, |window, _| window.find("download-message").label().unwrap().to_string());
    assert_eq!(message, "Only links that start with http:// or https:// can be downloaded.");
    let jobs = app.core.rt.block_on(app.core.session.jobs()).unwrap();
    assert!(jobs.is_empty(), "nothing was queued");
    app.finish(cx);
}

#[gpui_kit::test]
async fn a_conflict_is_asked_in_a_dialog_and_flagged_in_the_window(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    let (src, dst) = (app.folder("new"), app.folder("old"));
    std::fs::write(src.join("cut.txt"), b"the new version").unwrap();
    std::fs::write(dst.join("cut.txt"), b"old").unwrap();
    app.open_folder(cx, Side::Left, &src);
    app.open_folder(cx, Side::Right, &dst);

    app.click(cx, "left-row-cut.txt");
    app.press(cx, "f5");
    app.wait(cx, "the question", |window, _| window.try_find("answer-0").is_some());
    assert_eq!(std::fs::read(dst.join("cut.txt")).unwrap(), b"old", "nothing is replaced before the answer");
    // The window also says that something waits (status bar and the Queue entry).
    app.wait(cx, "the status bar to flag it", |window, _| window.try_find("status-attention").is_some());
    let waiting = app.with(cx, |window, _| window.find("status-attention").label().unwrap().to_string());
    assert_eq!(waiting, "1 waiting for your answer");

    let queue = cx.update(|cx| crate::queue::SharedQueue::get(cx));
    let question = queue.read_with(cx, |q, _| q.state.questions()[0].clone());
    assert!(matches!(question.kind, ls_engine::QuestionKind::Conflict { .. }));
    let replace = question.choices.iter().position(|c| *c == ls_engine::Choice::Overwrite).expect("Replace is offered");
    app.click(cx, &format!("answer-{replace}"));
    app.wait(cx, "the file to be replaced", |_, _| std::fs::read(dst.join("cut.txt")).unwrap() == b"the new version");
    app.wait(cx, "the dialog and the flag to go away", |window, _| {
        window.try_find("answer-0").is_none() && window.try_find("status-attention").is_none()
    });
    app.finish(cx);
}
