//! Going above the folder a server starts in, and bookmarks, from the window.

use crate::bridge::Shared;
use crate::files::table::Side;
use crate::shell::Page;
use crate::ui_tests::TestApp;
use gpui_kit::TestAppContext;
use gpui_kit::test::TestWindowExt as _;
use ls_config::{Remote, RemoteKind, SftpAuthKind};
use server::{PASSWORD, ServerOptions, TestServer, USER};

use crate::connect_tests::server;

const MODIFIER: &str = if cfg!(target_os = "macos") { "cmd" } else { "ctrl" };

/// A server that starts in `/home/me`, with something in that folder, beside it and at the top.
fn start_server(app: &TestApp) -> TestServer {
    let options = ServerOptions { home: "/home/me".into(), ..Default::default() };
    let server = app.core.rt.block_on(TestServer::start(options));
    std::fs::create_dir_all(server.root().join("home/me/footage")).unwrap();
    std::fs::create_dir_all(server.root().join("home/others")).unwrap();
    std::fs::create_dir_all(server.root().join("srv")).unwrap();
    std::fs::write(server.root().join("home/me/footage/reel.mov"), b"reel").unwrap();
    server
}

fn location(app: &TestApp, cx: &mut TestAppContext) -> String {
    app.frame(cx);
    app.shell.read_with(cx, |s, cx| s.files.read(cx).pane(Side::Left).read(cx).location().to_string())
}

/// Wait for the names in the left pane. A question about the server's key is answered with yes.
fn shows(app: &TestApp, cx: &mut TestAppContext, expect: &[&str]) {
    for _ in 0..2 {
        app.wait(cx, &format!("{expect:?} in the left pane"), |window, cx| {
            window.try_find("trust-yes").is_some()
                || app.shell.read(cx).files.read(cx).pane(Side::Left).read(cx).names(cx) == expect
        });
        if !app.has(cx, "trust-yes") {
            return;
        }
        app.click(cx, "trust-yes");
    }
}

fn type_path(app: &TestApp, cx: &mut TestAppContext, path: &str) {
    app.click(cx, "left-path");
    app.press(cx, &format!("{MODIFIER}-a"));
    app.type_text(cx, path);
    app.press(cx, "enter");
}

fn save_remote(app: &TestApp, cx: &mut TestAppContext, port: u16) {
    app.core.secrets.set(&ls_config::remote_key("studio", "password"), PASSWORD).unwrap();
    cx.update(|cx| {
        Shared::get(cx).update(cx, |s, cx| {
            let mut remotes = s.remotes.clone();
            let kind = RemoteKind::Sftp {
                host: "127.0.0.1".into(),
                port,
                user: USER.into(),
                auth: SftpAuthKind::Password,
                key_file: String::new(),
                root: String::new(),
                proxy_jump: String::new(),
            };
            remotes.upsert(Remote { name: "studio".into(), kind, max_connections: 0 }).unwrap();
            s.save_remotes(remotes, cx).unwrap();
        })
    });
}

#[gpui_kit::test]
async fn a_new_server_opens_in_its_home_folder_and_up_goes_above_it(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    let server = start_server(&app);
    app.click(cx, "nav-remotes");
    app.click(cx, "remote-add");
    let port = server.port.to_string();
    for (field, value) in [
        ("remote-name", "studio"),
        ("remote-host", "127.0.0.1"),
        ("remote-port", port.as_str()),
        ("remote-user", USER),
        ("remote-password", PASSWORD),
    ] {
        app.click(cx, field);
        app.type_text(cx, value);
    }
    app.click(cx, "remote-test");
    app.wait(cx, "the host key question", |window, _| window.try_find("trust-yes").is_some());
    app.click(cx, "trust-yes");
    app.wait(cx, "the test", |window, _| {
        window.try_find("remote-test-result").is_some_and(|r| r.label() != Some("Connecting…"))
    });
    let tested = app.label(cx, "remote-test-result").unwrap();
    assert!(tested.ends_with("1 item in /home/me."), "{tested}");
    app.click(cx, "remote-save");
    app.click(cx, "nav-files");

    type_path(&app, cx, "studio:");
    shows(&app, cx, &["footage"]);
    assert_eq!(location(&app, cx), "studio:home/me");
    app.click(cx, "left-up");
    shows(&app, cx, &["me", "others"]);
    app.click(cx, "left-up");
    shows(&app, cx, &["home", "srv"]);
    // The very top: nowhere to go.
    app.click(cx, "left-up");
    assert_eq!(location(&app, cx), "studio:");
    // The top has a path of its own, different from where the server starts.
    type_path(&app, cx, "studio:/");
    shows(&app, cx, &["home", "srv"]);
    app.finish(cx);
}

#[gpui_kit::test]
async fn a_sync_job_needs_a_folder_on_a_server(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    save_remote(&app, cx, 1);
    let from = app.folder("from");
    app.click(cx, "nav-sync");
    app.click(cx, "sync-new");
    for (field, text) in [("job-name", "up"), ("pair-0-left", from.to_str().unwrap()), ("pair-0-right", "studio:")] {
        app.click(cx, field);
        app.press(cx, &format!("{MODIFIER}-a"));
        app.type_text(cx, text);
    }
    app.click(cx, "job-save");
    assert!(app.has(cx, "job-save"), "the editor stays open");
    let center = cx.update(|cx| crate::sync::center::SharedSync::get(cx));
    assert!(center.read_with(cx, |c, _| c.jobs.jobs.is_empty()));
    app.click(cx, "pair-0-right");
    app.type_text(cx, "/home/me/backup");
    app.click(cx, "job-save");
    let saved = center.read_with(cx, |c, _| c.jobs.jobs[0].pairs[0].right.to_string());
    assert_eq!(saved, "studio:home/me/backup");
    app.finish(cx);
}

#[gpui_kit::test]
async fn folders_are_bookmarked_opened_renamed_and_forgotten(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    let server = start_server(&app);
    save_remote(&app, cx, server.port);
    let names = |cx: &mut TestAppContext| -> Vec<String> {
        cx.update(|cx| Shared::get(cx).read(cx).bookmarks.list.iter().map(|b| b.name.clone()).collect())
    };
    app.click(cx, "nav-remotes");
    assert!(app.has(cx, "bookmarks-empty"));
    app.click(cx, "nav-files");

    // From the folder shown: the name of the folder is suggested.
    type_path(&app, cx, "studio:/home/me/footage");
    shows(&app, cx, &["reel.mov"]);
    app.click(cx, "left-bookmark");
    app.press(cx, "enter");
    assert_eq!(names(cx), ["footage"]);

    // Typed on the Remotes page, for another place. A remote that does not exist is refused there.
    let local = app.folder("rushes");
    std::fs::write(local.join("a.mov"), b"a").unwrap();
    app.click(cx, "nav-remotes");
    app.click(cx, "bookmark-add");
    app.type_text(cx, "nowhere:/x");
    app.press(cx, "enter");
    assert!(app.has(cx, "prompt-ok"), "still asking");
    app.press(cx, &format!("{MODIFIER}-a"));
    app.type_text(cx, local.to_str().unwrap());
    app.press(cx, "enter");
    assert_eq!(names(cx), ["footage", "rushes"]);
    let saved = ls_config::Bookmarks::load(&app.core.paths).unwrap();
    assert_eq!(saved.list.len(), 2);

    // Open both; each brings the Files page.
    app.click(cx, "bookmark-open-1");
    assert_eq!(app.shell.read_with(cx, |s, _| s.page()), Page::Files);
    shows(&app, cx, &["a.mov"]);
    app.click(cx, "nav-remotes");
    app.click(cx, "bookmark-open-0");
    shows(&app, cx, &["reel.mov"]);

    app.click(cx, "nav-remotes");
    app.click(cx, "bookmark-rename-0");
    app.press(cx, &format!("{MODIFIER}-a"));
    app.type_text(cx, "Rushes");
    app.press(cx, "enter");
    assert!(app.has(cx, "prompt-ok"), "that name is taken");
    app.press(cx, &format!("{MODIFIER}-a"));
    app.type_text(cx, "Studio reels");
    app.press(cx, "enter");
    assert_eq!(names(cx), ["Studio reels", "rushes"]);
    app.click(cx, "bookmark-remove-1");
    assert_eq!(names(cx), ["Studio reels"]);
    assert!(local.exists());

    // Ctrl+D in the list of a bookmarked folder takes the bookmark away.
    app.click(cx, "nav-files");
    app.click(cx, "left-row-reel.mov");
    app.press(cx, &format!("{MODIFIER}-d"));
    assert!(names(cx).is_empty());

    // Removing a remote removes its bookmarks.
    app.press(cx, &format!("{MODIFIER}-d"));
    app.press(cx, "enter");
    assert_eq!(names(cx), ["footage"]);
    app.click(cx, "nav-remotes");
    app.click(cx, "remote-studio");
    // Below the fold in a small window.
    app.tab_to(cx, "remote-remove");
    app.press(cx, "enter");
    app.click(cx, "ok");
    assert!(names(cx).is_empty());
    app.finish(cx);
}

#[gpui_kit::test]
async fn both_sides_are_bookmarked_together_and_imported_from_filezilla(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    let server = start_server(&app);
    let (local, away) = (app.folder("rushes"), app.folder("away"));
    std::fs::write(local.join("a.mov"), b"a").unwrap();
    let both = |cx: &mut TestAppContext| {
        app.frame(cx);
        app.shell.read_with(cx, |s, cx| {
            let files = s.files.read(cx);
            let at = |side| files.pane(side).read(cx).location().to_string();
            (at(Side::Left), at(Side::Right), files.browsing_together())
        })
    };

    // A site with a bookmark that synchronizes browsing.
    let sites = app.folder("filezilla").join("sitemanager.xml");
    let site = format!(
        "<FileZilla3><Servers><Server><Host>127.0.0.1</Host><Port>{}</Port><Protocol>1</Protocol><User>{USER}</User>\
         <Logontype>2</Logontype><Name>studio</Name><Bookmark><Name>Reels</Name><LocalDir>{}</LocalDir>\
         <RemoteDir>1 0 4 home 2 me 7 footage</RemoteDir><SyncBrowsing>1</SyncBrowsing></Bookmark></Server></Servers></FileZilla3>",
        server.port,
        local.display()
    );
    std::fs::write(&sites, site).unwrap();
    app.core.secrets.set(&ls_config::remote_key("studio", "password"), PASSWORD).unwrap();
    app.click(cx, "nav-remotes");
    app.click(cx, "import-path");
    app.type_text(cx, sites.to_str().unwrap());
    app.click(cx, "import-filezilla");
    let said = app.label(cx, "remote-message").unwrap();
    assert!(said.contains("studio, 1 bookmark"), "{said}");
    // A second time changes nothing.
    app.click(cx, "import-filezilla");
    let said = app.label(cx, "remote-message").unwrap();
    assert!(said.contains("Nothing new"), "{said}");

    // It opens both folders and browses them together.
    app.click(cx, "bookmark-open-0");
    assert_eq!(app.shell.read_with(cx, |s, _| s.page()), Page::Files);
    shows(&app, cx, &["a.mov"]);
    let opened = both(cx);
    assert!(opened.0.ends_with("rushes"), "{opened:?}");
    assert_eq!((opened.1.as_str(), opened.2), ("studio:home/me/footage", true));
    app.wait(cx, "the server's folder", |window, cx| {
        window.try_find("trust-yes").is_some()
            || app.shell.read(cx).files.read(cx).pane(Side::Right).read(cx).names(cx) == ["reel.mov"]
    });
    if app.has(cx, "trust-yes") {
        app.click(cx, "trust-yes");
    }

    // The same pair is not added twice; another one is, as the sides are now.
    app.click(cx, "bookmark-both");
    app.press(cx, "enter");
    assert!(app.has(cx, "prompt-ok"), "these folders are bookmarked already");
    app.press(cx, "escape");
    app.click(cx, "browse-together");
    app.open_folder(cx, Side::Left, &away);
    app.open_folder(cx, Side::Right, &local);
    app.click(cx, "bookmark-both");
    app.press(cx, "enter");
    let list = cx.update(|cx| Shared::get(cx).read(cx).bookmarks.list.clone());
    assert_eq!(list.len(), 2);
    assert!(list[0].together && !list[1].together);
    assert!(list[1].path.ends_with("rushes") && list[1].left.as_ref().unwrap().path.ends_with("away"));

    // Going from one pair to the other brings its way of browsing.
    for (n, together) in [(0, true), (1, false)] {
        app.click(cx, "nav-remotes");
        app.click(cx, &format!("bookmark-open-{n}"));
        assert_eq!(both(cx).2, together);
    }
    assert!(both(cx).0.ends_with("away"));
    app.finish(cx);
}
