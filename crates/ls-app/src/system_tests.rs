//! What reaches outside the window (notifications, sleep, updates, the browser
//! extension), driven through the real window with recording stand-ins. No
//! real notification is shown, nothing is registered, and the only network
//! peer is a server started here on 127.0.0.1.

use crate::awake::testing::Recorder as AwakeRecorder;
use crate::extension::testing::FakeRunner;
use crate::files::table::Side;
use crate::osnotify::testing::Recorder;
use crate::osnotify::{Note, Outcome};
use crate::sync::center::now_ms;
use crate::tray::TrayAction;
use crate::ui_tests::TestApp;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{TestAppContext, VisualTestContext};
use std::sync::Arc;

fn label(app: &TestApp, cx: &mut TestAppContext, id: &'static str) -> String {
    app.with(cx, |window, _| window.try_find(id).and_then(|e| e.label().map(|l| l.to_string())).unwrap_or_default())
}

fn note(job: i64, outcome: Outcome) -> Note {
    Note { job, label: format!("Copy {job}"), outcome }
}

#[gpui_kit::test]
async fn notifications_are_coalesced_and_only_shown_when_the_window_is_away(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    let recorder = Recorder::default();
    app.shell.update(cx, |shell, _| shell.set_notifier(Arc::new(recorder.clone())));
    let shell = app.shell.clone();

    // The window is in front: the message inside the window is enough.
    shell.update(cx, |s, cx| s.os_note(note(1, Outcome::Done), true, 0, cx));
    shell.update(cx, |s, _| s.flush_notes(10_000));
    assert_eq!(recorder.shown(), []);

    // Away: one job, told by name once its two seconds are over.
    shell.update(cx, |s, cx| s.os_note(note(2, Outcome::Failed(Some("the disk is full".into()))), false, 20_000, cx));
    shell.update(cx, |s, _| s.flush_notes(21_000));
    assert_eq!(recorder.shown(), [], "still collecting");
    shell.update(cx, |s, _| s.flush_notes(22_000));
    assert_eq!(recorder.shown(), [("Copy 2".to_string(), "Failed: the disk is full".to_string())]);

    // Several within two seconds: one summary. A job already told is not told again.
    shell.update(cx, |s, cx| {
        s.os_note(note(3, Outcome::Done), false, 30_000, cx);
        s.os_note(note(4, Outcome::Done), false, 30_500, cx);
        s.os_note(note(5, Outcome::NeedsAnswer("“a.mov” already exists".into())), false, 31_000, cx);
        s.os_note(note(2, Outcome::Failed(None)), false, 31_500, cx);
        s.flush_notes(32_000);
    });
    assert_eq!(recorder.shown().len(), 2);
    assert_eq!(
        recorder.shown()[1],
        ("Lumiere Sync".to_string(), "2 jobs finished, 1 job is waiting for your answer.".to_string())
    );

    // Switched off in Settings: nothing.
    let state = cx.update(|cx| crate::bridge::Shared::get(cx));
    state.update(cx, |s, cx| s.update_settings(cx, |s| s.ui.notifications = false)).unwrap();
    shell.update(cx, |s, cx| s.os_note(note(6, Outcome::Done), false, 40_000, cx));
    shell.update(cx, |s, _| s.flush_notes(50_000));
    assert_eq!(recorder.shown().len(), 2);
    app.finish(cx);
}

#[gpui_kit::test]
async fn a_real_job_that_finishes_while_the_window_is_away_is_notified_once(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    let recorder = Recorder::default();
    app.shell.update(cx, |shell, _| shell.set_notifier(Arc::new(recorder.clone())));
    let (src, dst) = (app.folder("from"), app.folder("to"));
    std::fs::write(src.join("one.txt"), b"first").unwrap();
    std::fs::write(src.join("two.txt"), b"second").unwrap();
    app.open_folder(cx, Side::Left, &src);
    app.open_folder(cx, Side::Right, &dst);

    // In front: the copy finishes and nothing is shown outside the window.
    app.with(cx, |window, _| window.activate_window());
    app.frame(cx);
    assert!(app.with(cx, |window, _| window.is_window_active()), "the window is in front");
    app.click(cx, "left-row-one.txt");
    app.click(cx, "left-copy");
    app.wait(cx, "the first job to finish", |_, cx| {
        app.shell.read(cx).queue_state(cx).jobs().filter(|j| j.state.is_finished()).count() == 1
    });
    app.shell.update(cx, |s, _| s.flush_notes(now_ms() + 60_000));
    assert_eq!(recorder.shown(), []);

    // Another program comes to the front; the next copy is told about.
    app.click(cx, "left-row-two.txt");
    VisualTestContext::from_window(app.window, cx).deactivate_window();
    assert!(!app.with(cx, |window, _| window.is_window_active()));
    app.click(cx, "left-copy");
    app.wait(cx, "the second job to finish", |_, cx| {
        app.shell.read(cx).queue_state(cx).jobs().filter(|j| j.state.is_finished()).count() == 2
    });
    app.shell.update(cx, |s, _| s.flush_notes(now_ms() + 60_000));
    let shown = recorder.shown();
    assert_eq!(shown.len(), 1, "{shown:?}");
    assert!(shown[0].0.contains("two.txt"), "the job's own label is the title: {shown:?}");
    assert_eq!(shown[0].1, "Finished.");
    app.shell.update(cx, |s, _| s.flush_notes(now_ms() + 120_000));
    assert_eq!(recorder.shown().len(), 1, "once");
    app.finish(cx);
}

#[gpui_kit::test]
async fn the_computer_is_kept_awake_only_while_jobs_run(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    let recorder = AwakeRecorder::default();
    let asked = recorder.0.clone();
    app.shell.update(cx, |shell, _| shell.set_awake(Box::new(recorder)));
    let shell = app.shell.clone();
    assert!(cx.update(|cx| crate::bridge::Shared::get(cx)).read_with(cx, |s, _| s.settings.ui.prevent_sleep));

    shell.update(cx, |s, cx| s.apply_awake(0, cx));
    assert!(asked.borrow().is_empty(), "idle: nothing to ask for");
    shell.update(cx, |s, cx| s.apply_awake(1, cx));
    shell.update(cx, |s, cx| s.apply_awake(3, cx));
    assert_eq!(*asked.borrow(), [true], "asked once, however many jobs run");
    shell.update(cx, |s, cx| s.apply_awake(0, cx));
    assert_eq!(*asked.borrow(), [true, false], "released when idle");

    // The switch in Settings turns it off.
    app.click(cx, "nav-settings");
    to_the_bottom(&app, cx);
    app.click(cx, "prevent-sleep");
    assert!(!cx.update(|cx| crate::bridge::Shared::get(cx)).read_with(cx, |s, _| s.settings.ui.prevent_sleep));
    shell.update(cx, |s, cx| s.apply_awake(2, cx));
    assert_eq!(*asked.borrow(), [true, false], "off: never asked");

    // A real copy with the switch on again: awake while it runs, released after.
    app.click(cx, "prevent-sleep");
    let (src, dst) = (app.folder("from"), app.folder("to"));
    std::fs::write(src.join("one.txt"), b"first").unwrap();
    app.click(cx, "nav-files");
    app.open_folder(cx, Side::Left, &src);
    app.open_folder(cx, Side::Right, &dst);
    app.click(cx, "left-row-one.txt");
    app.click(cx, "left-copy");
    app.wait(cx, "the copy", |_, cx| {
        app.shell.read(cx).queue_state(cx).jobs().filter(|j| j.state.is_finished()).count() == 1
    });
    app.frame(cx);
    let asked = asked.borrow().clone();
    assert_eq!(asked.last(), Some(&false), "released at the end: {asked:?}");
    assert!(asked.len() % 2 == 0, "every request was taken back: {asked:?}");
    app.finish(cx);
}

/// Turn the wheel over the settings form until its end is on screen.
fn to_the_bottom(app: &TestApp, cx: &mut TestAppContext) {
    scroll_down_over(app, cx, "retries");
}

/// The same once the end is already near: the wheel must be over something on screen.
fn further_down(app: &TestApp, cx: &mut TestAppContext) {
    scroll_down_over(app, cx, "check-updates");
}

fn scroll_down_over(app: &TestApp, cx: &mut TestAppContext, id: &'static str) {
    app.with(cx, |window, cx| {
        let down = gpui_kit::ScrollDelta::Pixels(gpui_kit::point(gpui_kit::px(0.), gpui_kit::px(-20_000.)));
        window.scroll(id, down, cx);
    });
    app.frame(cx);
}

/// A stand-in for the release server on this computer.
fn serve_release(app: &TestApp, body: &'static str) -> String {
    let rt = app.core.rt.clone();
    let listener = rt.block_on(tokio::net::TcpListener::bind("127.0.0.1:0")).unwrap();
    let url = format!("http://{}/latest", listener.local_addr().unwrap());
    let router = axum::Router::new().route("/latest", axum::routing::get(move || async move { body }));
    rt.spawn(async move { axum::serve(listener, router).await.unwrap() });
    url
}

/// SEC-6: the button in the status bar fetches the package, and only a signed one is kept.
#[gpui_kit::test]
async fn a_signed_update_is_downloaded_and_anything_else_is_not(cx: &mut TestAppContext) {
    use std::sync::{Arc, Mutex};
    let app = TestApp::start(cx).await;
    let folder = app.folder("downloads");
    let dir = folder.display().to_string();
    cx.update(|cx| crate::bridge::Shared::get(cx).update(cx, |s, cx| s.update_settings(cx, |s| s.downloads.dir = dir)))
        .unwrap();

    let name = match std::env::consts::OS {
        "windows" => ls_update::package_name("99.0.0", "windows-x86_64", "zip"),
        "macos" => ls_update::package_name("99.0.0", "macos-universal", "dmg"),
        _ => ls_update::package_name("99.0.0", &format!("linux-{}", std::env::consts::ARCH), "AppImage"),
    };
    let secret = ls_update::new_secret().unwrap();
    let list_for = |name: &str, body: &[u8]| {
        use sha2::Digest as _;
        format!("{}  {name}\n", ls_update::to_hex(&sha2::Sha256::digest(body)))
    };
    let list = list_for(&name, b"the package");
    // What the server has: the list, its signature, the package.
    type Files = [Vec<u8>; 3];
    let files: Arc<Mutex<Files>> = Arc::default();
    let serve = |list: &str, signature: String, package: &[u8]| {
        *files.lock().unwrap() = [list.as_bytes().to_vec(), signature.into_bytes(), package.to_vec()];
    };

    let rt = app.core.rt.clone();
    let listener = rt.block_on(tokio::net::TcpListener::bind("127.0.0.1:0")).unwrap();
    let site = format!("http://{}/", listener.local_addr().unwrap());
    let asset = |name: &str, n: usize| format!(r#"{{"name":"{name}","browser_download_url":"{site}file/{n}"}}"#);
    let body = format!(
        r#"{{"tag_name":"v99.0.0","assets":[{},{},{}]}}"#,
        asset("SHA256SUMS", 0),
        asset("SHA256SUMS.sig", 1),
        asset(&name, 2)
    );
    let held = files.clone();
    let router = axum::Router::new().route("/latest", axum::routing::get(move || async move { body })).route(
        "/file/{n}",
        axum::routing::get(move |axum::extract::Path(n): axum::extract::Path<usize>| async move {
            held.lock().unwrap()[n].clone()
        }),
    );
    rt.spawn(async move { axum::serve(listener, router).await.unwrap() });

    // A build without a key only tells.
    app.shell.update(cx, |s, cx| {
        s.update_trust = crate::updates::Trust { key: None, site: site.clone() };
        s.check_for_updates(format!("{site}latest"), cx);
    });
    app.wait(cx, "the notice", |_, cx| app.shell.read(cx).update_available().is_some());
    app.frame(cx);
    assert!(!app.has(cx, "update-get"));
    app.shell.update(cx, |s, cx| {
        s.update_trust.key = Some(ls_update::public_key(&secret));
        cx.notify();
    });
    app.frame(cx);

    let is = |app: &TestApp, cx: &mut TestAppContext, words: &str| {
        app.click(cx, "update-get");
        app.wait(cx, words, |window, _| {
            window.try_find("update-notice").and_then(|e| e.label().map(|l| l.contains(words))).unwrap_or(false)
        });
        app.frame(cx);
    };
    let empty = || std::fs::read_dir(&folder).unwrap().count() == 0;
    // Signed by somebody else.
    serve(&list, ls_update::sign(&ls_update::new_secret().unwrap(), list.as_bytes()), b"the package");
    is(&app, cx, "not signed by the makers");
    assert!(empty());
    // Our signature, another package.
    serve(&list, ls_update::sign(&secret, list.as_bytes()), b"another one");
    is(&app, cx, "does not match the signed list");
    assert!(empty(), "nothing is left behind");
    // The signed list of an older release.
    let old = list_for(&name.replace("99.0.0", "1.0.0"), b"the package");
    serve(&old, ls_update::sign(&secret, old.as_bytes()), b"the package");
    is(&app, cx, "does not contain");
    assert!(empty());
    // All as it should be.
    serve(&list, ls_update::sign(&secret, list.as_bytes()), b"the package");
    is(&app, cx, "its signature is right");
    assert_eq!(std::fs::read(folder.join(&name)).unwrap(), b"the package");
    assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1);
    assert_eq!(app.label(cx, "update-get").as_deref(), Some("Show in folder"));
    app.finish(cx);
}

#[gpui_kit::test]
async fn a_newer_version_is_announced_in_the_status_bar(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    assert!(!app.has(cx, "update-notice"));
    assert!(app.shell.read_with(cx, |s, _| s.update_available().is_none()), "tests never ask on their own");

    // Nothing newer: nothing is shown.
    let url = serve_release(&app, r#"{"tag_name":"v0.0.1","html_url":"https://gitea.lolumi.com/x"}"#);
    app.shell.update(cx, |s, cx| s.check_for_updates(url, cx));
    // An answer that is not a release, and a server that is not there: silent.
    let url = serve_release(&app, "<html>maintenance</html>");
    app.shell.update(cx, |s, cx| s.check_for_updates(url, cx));
    app.shell.update(cx, |s, cx| s.check_for_updates("http://127.0.0.1:9/latest".into(), cx));

    // Newer, but its page is somewhere else: the notice without a button.
    let url = serve_release(&app, r#"{"tag_name":"v98.0.0","html_url":"https://evil.example/get"}"#);
    app.shell.update(cx, |s, cx| s.check_for_updates(url, cx));
    app.wait(cx, "the notice", |_, cx| app.shell.read(cx).update_available().is_some());
    app.frame(cx);
    assert_eq!(label(&app, cx, "update-notice"), "Version 98.0.0 is available");
    assert!(!app.has(cx, "update-page"), "a page elsewhere is never offered");

    // Newer, with the project's own page: the button opens exactly that page.
    let page = "https://gitea.lolumi.com/eldiren/lumiere-sync/releases/tag/v99.1.0";
    let url = serve_release(
        &app,
        r#"{"tag_name":"v99.1.0","html_url":"https://gitea.lolumi.com/eldiren/lumiere-sync/releases/tag/v99.1.0"}"#,
    );
    app.shell.update(cx, |s, cx| s.check_for_updates(url, cx));
    app.wait(cx, "the newer notice", |_, cx| {
        app.shell.read(cx).update_available().is_some_and(|r| r.version == "99.1.0")
    });
    app.frame(cx);
    assert_eq!(label(&app, cx, "update-notice"), "Version 99.1.0 is available");
    assert_eq!(cx.opened_url(), None, "nothing opens by itself");
    app.click(cx, "update-page");
    assert_eq!(cx.opened_url().as_deref(), Some(page));
    app.finish(cx);
}

#[gpui_kit::test]
async fn settings_has_the_privacy_and_background_switches(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    let state = cx.update(|cx| crate::bridge::Shared::get(cx));
    app.click(cx, "nav-settings");
    to_the_bottom(&app, cx);
    let help = label(&app, cx, "check-updates-help");
    assert!(help.contains("Lumiere Sync only tells you; it never installs updates by itself"), "{help}");
    assert!(help.contains("no account, no identifiers"), "{help}");

    let read = |cx: &mut TestAppContext| {
        state.read_with(cx, |s, _| {
            (s.settings.privacy.check_for_updates, s.settings.ui.close_to_tray, s.settings.ui.prevent_sleep)
        })
    };
    assert_eq!(read(cx), (true, false, true), "the defaults");
    app.click(cx, "check-updates");
    app.click(cx, "close-to-tray");
    app.click(cx, "prevent-sleep");
    assert_eq!(read(cx), (false, true, false));
    // They are in the settings file, not only in memory.
    let saved = ls_config::Settings::load(&app.core.paths).unwrap();
    assert!(!saved.privacy.check_for_updates && saved.ui.close_to_tray && !saved.ui.prevent_sleep);
    app.finish(cx);
}

#[gpui_kit::test]
async fn the_browser_extension_is_set_up_through_lsync(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    let page = app.shell.read_with(cx, |shell, _| shell.settings.clone());
    app.click(cx, "nav-settings");
    to_the_bottom(&app, cx);
    assert_eq!(label(&app, cx, "ext-state"), "Checking the browsers…", "nothing is run until the real app starts");

    let fake = FakeRunner::default();
    *fake.status_stdout.lock().unwrap() = concat!(
        r#"{"browser":"Chrome","manifest":"C:\\m\\chrome.json","state":"not registered"}"#,
        "\n",
        r#"{"browser":"Firefox","manifest":"C:\\m\\firefox.json","state":"not installed"}"#,
        "\n"
    )
    .to_string();
    page.update(cx, |p, cx| p.set_extension_runner(Arc::new(fake.clone()), cx));
    app.wait(cx, "the browsers to be listed", |window, _| window.try_find("ext-browser-0").is_some());
    further_down(&app, cx);
    assert_eq!(label(&app, cx, "ext-browser-0"), "Chrome: Not connected");
    assert_eq!(label(&app, cx, "ext-browser-1"), "Firefox: This browser is not installed");
    assert_eq!(*fake.calls.lock().unwrap(), [vec!["--json", "extension", "status"]], "only looked so far");

    // Disconnect has nothing to do; Connect runs `lsync extension register`, then looks again.
    app.click(cx, "ext-disconnect");
    assert_eq!(fake.calls.lock().unwrap().len(), 1, "Disconnect is disabled while nothing is connected");
    *fake.status_stdout.lock().unwrap() =
        r#"{"browser":"Chrome","manifest":"C:\\m\\chrome.json","state":"registered"}"#.to_string();
    app.click(cx, "ext-connect");
    app.wait(cx, "the answer", |window, _| window.try_find("ext-message").is_some());
    further_down(&app, cx);
    assert!(label(&app, cx, "ext-message").starts_with("Connected."));
    assert_eq!(label(&app, cx, "ext-browser-0"), "Chrome: Connected");
    assert_eq!(fake.calls.lock().unwrap()[1..], [vec!["extension", "register"], vec!["--json", "extension", "status"]]);

    // A failure is shown as lsync said it.
    *fake.fail_with.lock().unwrap() = Some("Chrome could not be unregistered: access denied".into());
    app.click(cx, "ext-disconnect");
    app.wait(cx, "the failure", |window, _| {
        window.try_find("ext-message").is_some_and(|e| e.label().is_some_and(|l| l.contains("access denied")))
    });
    assert_eq!(fake.calls.lock().unwrap()[3], ["extension", "unregister"]);

    // No lsync beside the app: said plainly, and the buttons do nothing.
    page.update(cx, |p, cx| p.set_extension_runner(Arc::new(crate::extension::LsyncRunner), cx));
    app.wait(cx, "the missing program to be noticed", |window, _| window.try_find("ext-state").is_some());
    further_down(&app, cx);
    assert!(label(&app, cx, "ext-state").contains("was not found beside Lumiere Sync"));
    app.finish(cx);
}

#[gpui_kit::test]
async fn pause_all_and_resume_all_from_the_tray_reach_the_queue(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    // With an empty queue they do nothing and do not fail; Open brings the window forward.
    app.with(cx, |window, cx| {
        app.shell.update(cx, |s, cx| {
            s.tray_action(TrayAction::PauseAll, window, cx);
            s.tray_action(TrayAction::ResumeAll, window, cx);
            s.tray_action(TrayAction::Open, window, cx);
        })
    });
    app.frame(cx);
    assert!(app.has(cx, "status-transfers"));
    app.finish(cx);
}
