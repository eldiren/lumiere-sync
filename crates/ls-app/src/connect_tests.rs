//! Connecting to a server from the window: the form, the question about the
//! host key, the sign-in prompt, and a copy from the server afterwards.

use crate::files::table::Side;
use crate::ui_tests::TestApp;
use gpui_kit::TestAppContext;
use gpui_kit::test::TestWindowExt as _;
use server::{PASSWORD, ServerOptions, TestServer, USER};

#[path = "../../ls-backend-sftp/tests/support/mod.rs"]
pub mod server;

#[path = "../../ls-backend-s3/tests/common/mod.rs"]
mod s3_server;

const MODIFIER: &str = if cfg!(target_os = "macos") { "cmd" } else { "ctrl" };

fn fill_in(app: &TestApp, cx: &mut TestAppContext, port: u16) {
    app.click(cx, "nav-remotes");
    app.click(cx, "remote-add");
    for (field, value) in [
        ("remote-name", "studio"),
        ("remote-host", "127.0.0.1"),
        ("remote-port", &port.to_string()),
        ("remote-user", USER),
    ] {
        app.click(cx, field);
        app.type_text(cx, value);
    }
}

fn test_result(app: &TestApp, cx: &mut TestAppContext) -> String {
    app.wait(cx, "the connection test", |window, _| {
        window.try_find("remote-test-result").is_some_and(|r| r.label() != Some("Connecting…"))
    });
    app.label(cx, "remote-test-result").unwrap()
}

#[gpui_kit::test]
async fn a_server_is_trusted_signed_in_to_browsed_and_copied_from(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    let server = app.core.rt.block_on(TestServer::start(ServerOptions::default()));
    std::fs::create_dir(server.root().join("masters")).unwrap();
    std::fs::write(server.root().join("masters/reel.mov"), vec![7u8; 300_000]).unwrap();
    let known = app.core.paths.known_hosts_file().expect("a test never touches the SSH files of the user");

    fill_in(&app, cx, server.port);
    app.click(cx, "remote-password");
    app.type_text(cx, PASSWORD);

    // An unknown server: the keyboard starts on "Do not connect".
    app.click(cx, "remote-test");
    app.wait(cx, "the host key question", |window, _| window.try_find("trust-yes").is_some());
    assert!(app.focused(cx, "trust-no"));
    app.press(cx, "enter");
    let refused = test_result(&app, cx);
    assert!(!refused.starts_with("Connected"), "{refused}");
    assert!(!known.exists(), "nothing is remembered about a refused server");
    assert_eq!(server.stats.sessions.load(std::sync::atomic::Ordering::SeqCst), 0);

    // Trusted: it is remembered and never asked again.
    app.click(cx, "remote-test");
    app.wait(cx, "the question again", |window, _| window.try_find("trust-yes").is_some());
    app.click(cx, "trust-yes");
    let connected = test_result(&app, cx);
    assert!(connected.starts_with("Connected to ") && connected.ends_with("1 item at the top."), "{connected}");
    assert!(known.exists());
    app.click(cx, "remote-save");
    assert!(app.has(cx, "remote-studio"));
    let saved = std::fs::read_to_string(app.core.paths.remotes_file()).unwrap();
    assert!(!saved.contains(PASSWORD), "the password is not in the file");

    let to = app.folder("to");
    app.open_folder(cx, Side::Right, &to);
    app.click(cx, "nav-files");
    app.click(cx, "left-path");
    app.press(cx, &format!("{MODIFIER}-a"));
    app.type_text(cx, "studio:masters");
    app.press(cx, "enter");
    app.wait(cx, "the folder on the server", |window, cx| {
        assert!(window.try_find("trust-yes").is_none(), "asked about a known server");
        app.shell.read(cx).files.read(cx).pane(Side::Left).read(cx).names(cx) == ["reel.mov"]
    });
    app.click(cx, "left-row-reel.mov");
    app.click(cx, "left-copy");
    app.wait(cx, "the copy", |_, _| to.join("reel.mov").exists());
    assert_eq!(std::fs::read(to.join("reel.mov")).unwrap(), vec![7u8; 300_000]);
    app.finish(cx);
}

#[gpui_kit::test]
async fn a_server_that_was_replaced_is_refused_and_a_wrong_password_is_named(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    let first = app.core.rt.block_on(TestServer::start(ServerOptions::default()));
    let port = first.port;
    fill_in(&app, cx, port);
    app.click(cx, "remote-password");
    app.type_text(cx, "wrong");
    app.click(cx, "remote-test");
    app.wait(cx, "the host key question", |window, _| window.try_find("trust-yes").is_some());
    app.click(cx, "trust-yes");
    let wrong = test_result(&app, cx);
    assert!(!wrong.starts_with("Connected"), "{wrong}");
    assert!(wrong.to_lowercase().contains("password") || wrong.to_lowercase().contains("sign"), "{wrong}");
    assert!(!wrong.contains("wrong\""), "{wrong}");

    // The same address with another key: no question, a refusal.
    drop(first);
    let _second = app.core.rt.block_on(async {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        TestServer::start_on(ServerOptions::default(), port).await
    });
    app.click(cx, "remote-test");
    let changed = test_result(&app, cx);
    assert!(!app.has(cx, "trust-yes"));
    assert!(changed.to_lowercase().contains("key") && !changed.starts_with("Connected"), "{changed}");
    app.finish(cx);
}

fn fill(app: &TestApp, cx: &mut TestAppContext, fields: &[(&str, &str)]) {
    for (field, value) in fields {
        app.click(cx, field);
        app.press(cx, &format!("{MODIFIER}-a"));
        app.type_text(cx, value);
    }
}

fn go_to(app: &TestApp, cx: &mut TestAppContext, place: &str, expect: &[&str]) {
    app.click(cx, "left-path");
    app.press(cx, &format!("{MODIFIER}-a"));
    app.type_text(cx, place);
    app.press(cx, "enter");
    shows(app, cx, expect);
}

fn shows(app: &TestApp, cx: &mut TestAppContext, expect: &[&str]) {
    app.wait(cx, &format!("{expect:?} in the left pane"), |_, cx| {
        app.shell.read(cx).files.read(cx).pane(Side::Left).read(cx).names(cx) == expect
    });
    app.frame(cx);
}

/// Rename the selected file or folder in the left pane with F2.
fn rename(app: &TestApp, cx: &mut TestAppContext, to: &str) {
    app.press(cx, "f2");
    assert!(app.has(cx, "prompt-ok"));
    app.press(cx, &format!("{MODIFIER}-a"));
    app.type_text(cx, to);
    app.press(cx, "enter");
}

#[gpui_kit::test]
async fn an_ftp_server_is_added_copied_to_and_renamed_on(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    let served = app.folder("served");
    let root = served.clone();
    let listener = app.core.rt.block_on(tokio::net::TcpListener::bind("127.0.0.1:0")).unwrap();
    let port = listener.local_addr().unwrap().port().to_string();
    let _guard = app.core.rt.enter();
    let ftp = libunftp::ServerBuilder::new(Box::new(move || unftp_sbe_fs::Filesystem::new(root.clone()).unwrap()))
        .build()
        .unwrap();
    app.core.rt.spawn(async move { ftp.listen_with_listener(listener).await });

    app.click(cx, "nav-remotes");
    app.click(cx, "remote-add");
    app.click(cx, "kind-ftp");
    fill(&app, cx, &[("remote-name", "press"), ("remote-host", "127.0.0.1"), ("remote-port", &port)]);
    fill(&app, cx, &[("remote-user", "tester"), ("remote-password", "s3cret-pass")]);
    // Encryption is the default, and a server without it is not used in the clear.
    app.click(cx, "remote-test");
    let refused = test_result(&app, cx);
    assert!(!refused.starts_with("Connected"), "{refused}");
    app.click(cx, "security-plain");
    app.click(cx, "remote-test");
    let connected = test_result(&app, cx);
    assert!(connected.starts_with("Connected to "), "{connected}");
    app.click(cx, "remote-save");
    assert!(!std::fs::read_to_string(app.core.paths.remotes_file()).unwrap().contains("s3cret-pass"));

    let from = app.folder("from");
    std::fs::write(from.join("page.pdf"), vec![9u8; 200_000]).unwrap();
    app.open_folder(cx, Side::Right, &from);
    app.click(cx, "nav-files");
    go_to(&app, cx, "press:", &[]);
    app.click(cx, "right-row-page.pdf");
    app.click(cx, "right-copy");
    app.wait(cx, "the upload", |_, _| served.join("page.pdf").exists());
    shows(&app, cx, &["page.pdf"]);
    assert_eq!(std::fs::read(served.join("page.pdf")).unwrap(), vec![9u8; 200_000]);
    app.click(cx, "left-row-page.pdf");
    rename(&app, cx, "cover.pdf");
    shows(&app, cx, &["cover.pdf"]);
    assert!(served.join("cover.pdf").exists() && !served.join("page.pdf").exists());
    app.finish(cx);
}

/// Object storage has no folders and no rename; in the window it does.
#[gpui_kit::test]
async fn a_bucket_is_added_and_a_folder_in_it_is_renamed_and_synced(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    let s3 = app.core.rt.block_on(s3_server::TestServer::start(&["film"]));
    for key in ["dailies/a.mov", "dailies/day 2/b.mov"] {
        s3.s3.seed("film", key, vec![5u8; 1000]);
    }
    app.click(cx, "nav-remotes");
    app.click(cx, "remote-add");
    app.click(cx, "kind-s3");
    app.click(cx, "provider-minio");
    fill(&app, cx, &[("remote-name", "vault"), ("remote-endpoint", &s3.endpoint()), ("remote-region", "us-east-1")]);
    fill(&app, cx, &[("remote-access-key", s3_server::ACCESS_KEY), ("remote-bucket", "film")]);
    fill(&app, cx, &[("remote-secret_key", "wrong")]);
    app.click(cx, "remote-test");
    let refused = test_result(&app, cx);
    assert!(!refused.starts_with("Connected"), "{refused}");
    fill(&app, cx, &[("remote-secret_key", s3_server::SECRET_KEY)]);
    app.click(cx, "remote-test");
    let connected = test_result(&app, cx);
    assert!(connected.starts_with("Connected to "), "{connected}");
    app.click(cx, "remote-save");
    assert!(!std::fs::read_to_string(app.core.paths.remotes_file()).unwrap().contains(s3_server::SECRET_KEY));

    app.click(cx, "nav-files");
    go_to(&app, cx, "vault:", &["dailies"]);
    app.click(cx, "left-row-dailies");
    rename(&app, cx, "rushes");
    shows(&app, cx, &["rushes"]);
    app.wait(cx, "the renamed folder", |_, _| {
        s3.s3.keys("film").iter().map(String::as_str).eq(["rushes/a.mov", "rushes/day 2/b.mov"])
    });

    // A sync from the bucket to this computer, through the preview.
    let to = app.folder("to");
    let right = ls_engine::Location::local(ls_backends::LocalBackend::vpath_for(&to).unwrap());
    let left = crate::files::model::parse_typed_path("vault:rushes", &right).unwrap();
    let center = cx.update(|cx| crate::sync::center::SharedSync::get(cx));
    let job = ls_sync::SyncJob::new("home", left, right, ls_sync::Mode::Update);
    center.update(cx, |c, cx| c.save_job(None, job, cx)).unwrap();
    app.click(cx, "nav-sync");
    app.click(cx, "sync-compare-home");
    app.wait(cx, "the comparison", |window, _| window.try_find("sync-synchronize").is_some());
    app.frame(cx);
    app.click(cx, "sync-synchronize");
    app.wait(cx, "the synced files", |_, _| to.join("a.mov").exists() && to.join("day 2/b.mov").exists());
    assert_eq!(std::fs::read(to.join("day 2/b.mov")).unwrap(), vec![5u8; 1000]);
    app.finish(cx);
}

/// A server that asks for a one-time code: the question is shown, and one code is enough for
/// browsing and for a copy that could use several connections.
#[gpui_kit::test]
async fn a_one_time_code_is_asked_for_and_the_answer_is_kept_nowhere(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    let server = app.core.rt.block_on(TestServer::start(ServerOptions::default()));
    std::fs::write(server.root().join("reel.mov"), vec![7u8; 40_000_000]).unwrap();
    fill_in(&app, cx, server.port);
    app.click(cx, "auth-interactive");
    app.click(cx, "remote-save");
    let to = app.folder("to");
    app.open_folder(cx, Side::Right, &to);
    app.click(cx, "nav-files");
    app.click(cx, "left-path");
    app.press(cx, &format!("{MODIFIER}-a"));
    app.type_text(cx, "studio:");
    app.press(cx, "enter");
    app.wait(cx, "the host key question", |window, _| window.try_find("trust-yes").is_some());
    app.click(cx, "trust-yes");
    app.wait(cx, "the code question", |window, _| window.try_find("prompt-ok").is_some());
    app.frame(cx);
    app.type_text(cx, server::KBD_CODE);
    app.press(cx, "enter");
    shows(&app, cx, &["reel.mov"]);
    app.click(cx, "left-row-reel.mov");
    app.click(cx, "left-copy");
    app.wait(cx, "the copy", |window, _| {
        assert!(window.try_find("prompt-ok").is_none(), "asked for another code during the copy");
        to.join("reel.mov").exists()
    });
    let saved = std::fs::read_to_string(app.core.paths.remotes_file()).unwrap();
    assert!(!saved.contains(server::KBD_CODE));
    app.finish(cx);
}

/// No Storj here: what can be seen without one is that a wrong grant is explained and not repeated.
#[gpui_kit::test]
async fn a_storj_access_grant_that_does_not_work_is_explained_and_not_shown(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    app.click(cx, "nav-remotes");
    app.click(cx, "remote-add");
    app.click(cx, "kind-storj");
    fill(&app, cx, &[("remote-name", "archive"), ("remote-access_grant", "notAGrant123"), ("remote-bucket", "film")]);
    app.click(cx, "remote-test");
    let refused = test_result(&app, cx);
    assert!(refused.contains("did not work") && !refused.contains("notAGrant123"), "{refused}");
    app.click(cx, "remote-save");
    assert!(app.has(cx, "remote-archive"));
    let saved = std::fs::read_to_string(app.core.paths.remotes_file()).unwrap();
    assert!(saved.contains("archive") && !saved.contains("notAGrant123"), "{saved}");
    app.finish(cx);
}
