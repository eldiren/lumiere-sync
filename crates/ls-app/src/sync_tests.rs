//! The Sync page driven through the real window, against real folders in a temporary place.

use crate::sync::center::{SharedSync, SyncCenter, now_ms};
use crate::sync::preview::{Phase, Preview};
use crate::ui_tests::TestApp;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, Entity, TestAppContext};
use ls_backends::LocalBackend;
use ls_config::LimitRule;
use ls_engine::Location;
use ls_sync::{Automation, DeletionPolicy, Jobs, Mode, SyncJob, Trigger};
use std::path::Path;

fn label(app: &TestApp, cx: &mut TestAppContext, id: &'static str) -> String {
    app.with(cx, |window, _| window.try_find(id).and_then(|e| e.label().map(|l| l.to_string())).unwrap_or_default())
}

fn at(folder: &Path) -> Location {
    Location::local(LocalBackend::vpath_for(folder).unwrap())
}

fn center(cx: &mut TestAppContext) -> Entity<SyncCenter> {
    cx.update(|cx| SharedSync::get(cx))
}

/// A saved job between two folders. Deleted files are removed for good so the
/// tests leave nothing in the recycle bin of the machine they run on.
fn save_job(cx: &mut TestAppContext, name: &str, left: &Path, right: &Path, mode: Mode) -> SyncJob {
    let mut job = SyncJob::new(name, at(left), at(right), mode);
    job.deleted = DeletionPolicy::Permanent;
    let saved = job.clone();
    center(cx).update(cx, |c, cx| c.save_job(None, job, cx)).unwrap();
    saved
}

fn preview(app: &TestApp, cx: &mut TestAppContext) -> Entity<Preview> {
    app.shell.read_with(cx, |shell, cx| shell.sync.read(cx).preview()).expect("the preview is open")
}

fn open_preview(app: &TestApp, cx: &mut TestAppContext, compare_button: &str) -> Entity<Preview> {
    app.click(cx, "nav-sync");
    app.click(cx, compare_button);
    let p = preview(app, cx);
    app.wait(cx, "the comparison", |_, cx| p.read(cx).phase() != Phase::Comparing);
    app.frame(cx);
    assert_eq!(p.read_with(cx, |p, _| p.phase()), Phase::Ready, "{}", label(app, cx, "preview-message"));
    p
}

fn sync_jobs_in_queue(app: &TestApp) -> usize {
    let jobs = app.core.rt.block_on(app.core.session.jobs()).unwrap();
    jobs.iter().filter(|j| j.label.starts_with("Synchronize: ")).count()
}

#[gpui_kit::test]
async fn a_job_made_in_the_form_is_saved_to_the_jobs_file(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    let (left, right) = (app.folder("left"), app.folder("right"));
    app.click(cx, "nav-sync");
    assert!(app.has(cx, "sync-empty"));
    app.click(cx, "sync-new");
    assert!(app.has(cx, "job-save"));

    // Saving an empty form says what is missing and saves nothing.
    app.click(cx, "job-save");
    assert_eq!(label(&app, cx, "job-message"), "Give the job a name.");
    assert!(!app.core.paths.jobs_file().exists());

    app.click(cx, "job-name");
    app.type_text(cx, "footage");
    app.click(cx, "pair-0-left");
    app.type_text(cx, &left.display().to_string());
    app.click(cx, "job-save");
    assert!(label(&app, cx, "job-message").starts_with("The right folder is needed"), "one folder is not enough");
    app.click(cx, "pair-0-right");
    app.type_text(cx, &right.display().to_string());
    app.click(cx, "mode-mirror");
    app.click(cx, "job-save");

    let jobs = Jobs::load(&app.core.paths.jobs_file()).unwrap();
    assert_eq!(jobs.jobs.len(), 1);
    let job = &jobs.jobs[0];
    assert_eq!((job.name.as_str(), job.mode), ("footage", Mode::Mirror));
    assert_eq!((&job.pairs[0].left, &job.pairs[0].right), (&at(&left), &at(&right)));
    assert!(!job.automation.enabled);
    // Back on the list, with the job on it.
    assert!(app.has(cx, "sync-job-footage") && app.has(cx, "sync-compare-footage"));
    assert_eq!(label(&app, cx, "sync-message"), "Saved the job “footage”.");
    assert!(label(&app, cx, "sync-times-footage").starts_with("Last complete run: never"));

    // Duplicate, then delete the copy: the confirmation says the folders stay.
    app.click(cx, "sync-duplicate-footage");
    assert!(app.has(cx, "sync-job-footage (copy)"));
    app.click(cx, "sync-delete-footage (copy)");
    assert!(app.has(cx, "ok") && app.has(cx, "cancel"));
    app.click(cx, "ok");
    app.frame(cx);
    assert!(!app.has(cx, "sync-job-footage (copy)"));
    assert_eq!(Jobs::load(&app.core.paths.jobs_file()).unwrap().jobs.len(), 1);
    assert!(left.is_dir() && right.is_dir());
    app.finish(cx);
}

#[gpui_kit::test]
async fn comparing_shows_the_plan_and_a_changed_direction_changes_the_totals(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    let (left, right) = (app.folder("left"), app.folder("right"));
    std::fs::write(left.join("new.txt"), b"12345").unwrap();
    std::fs::write(left.join("same.txt"), b"same").unwrap();
    std::fs::copy(left.join("same.txt"), right.join("same.txt")).unwrap();
    let mtime = std::fs::metadata(left.join("same.txt")).unwrap().modified().unwrap();
    std::fs::File::options().write(true).open(right.join("same.txt")).unwrap().set_modified(mtime).unwrap();
    std::fs::write(right.join("extra.txt"), b"123").unwrap();
    save_job(cx, "pair", &left, &right, Mode::Mirror);

    let p = open_preview(&app, cx, "sync-compare-pair");
    let rows = |cx: &mut TestAppContext| {
        p.read_with(cx, |p, cx| {
            let d = p.table.read(cx).delegate();
            let plan = d.plan().unwrap();
            d.visible().iter().map(|ix| plan.rows()[*ix as usize].path().to_string()).collect::<Vec<_>>()
        })
    };
    assert_eq!(rows(cx), ["extra.txt", "new.txt"]);
    let totals = label(&app, cx, "plan-totals");
    assert!(totals.contains("1 file to the right (5 bytes)"), "{totals}");
    assert!(totals.contains("1 file deleted on the right (3 bytes)"), "{totals}");
    assert!(totals.contains("1 file already equal"), "{totals}");
    assert_eq!(label(&app, cx, "row-0-action"), "→  Delete on the right");

    // Leave the extra file alone: the deletion leaves the totals.
    app.click(cx, "row-0-none");
    let totals = label(&app, cx, "plan-totals");
    assert!(!totals.contains("deleted"), "{totals}");
    assert!(totals.contains("1 file to the right"), "{totals}");
    // Turn it around instead: the extra file is copied to the left.
    app.click(cx, "row-0-left");
    let totals = label(&app, cx, "plan-totals");
    assert!(totals.contains("1 file to the left (3 bytes)"), "{totals}");
    assert_eq!(label(&app, cx, "row-0-action"), "←  Copy to the left");

    // A chip shows one kind of row only.
    app.click(cx, "chip-to-left");
    assert_eq!(rows(cx), ["extra.txt"]);
    app.click(cx, "chip-all");
    // The selection can be redirected in one go.
    app.click(cx, "plan-row-0");
    app.click(cx, "sel-none");
    assert!(!label(&app, cx, "plan-totals").contains("to the left"));

    // Nothing on disk changed by looking.
    assert!(!right.join("new.txt").exists() && right.join("extra.txt").exists() && !left.join("extra.txt").exists());
    app.click(cx, "sync-back");
    assert!(app.has(cx, "sync-job-pair"));
    app.finish(cx);
}

#[gpui_kit::test]
async fn a_mirror_run_copies_the_files_and_reports(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    let (left, right) = (app.folder("left"), app.folder("right"));
    std::fs::create_dir_all(left.join("sub")).unwrap();
    std::fs::write(left.join("a.txt"), b"alpha").unwrap();
    std::fs::write(left.join("sub").join("b.txt"), b"beta").unwrap();
    save_job(cx, "mirror", &left, &right, Mode::Mirror);

    let p = open_preview(&app, cx, "sync-compare-mirror");
    app.click(cx, "sync-synchronize");
    app.wait(cx, "the run", |_, cx| p.read(cx).phase() == Phase::Done);
    app.frame(cx);
    assert_eq!(std::fs::read(right.join("a.txt")).unwrap(), b"alpha");
    assert_eq!(std::fs::read(right.join("sub").join("b.txt")).unwrap(), b"beta");
    assert_eq!(label(&app, cx, "preview-message"), "Synchronized. Everything that was planned is done.");
    let report = label(&app, cx, "report-line-0");
    assert!(report.ends_with(": 3 items done, 0 failed, 0 skipped."), "{report}");
    // The work went through the queue like any other job.
    assert_eq!(sync_jobs_in_queue(&app), 1);

    // The list now knows when it last ran, and a second comparison finds nothing to do.
    app.click(cx, "sync-back");
    let times = label(&app, cx, "sync-times-mirror");
    assert!(times.starts_with("Last complete run: 20"), "{times}");
    let p = open_preview(&app, cx, "sync-compare-mirror");
    assert_eq!(p.read_with(cx, |p, cx| p.table.read(cx).delegate().visible().len()), 0);
    assert!(label(&app, cx, "plan-totals").starts_with("Already in step"));
    app.click(cx, "sync-synchronize");
    assert!(label(&app, cx, "preview-message").starts_with("There is nothing to do"));
    assert_eq!(sync_jobs_in_queue(&app), 1);
    app.finish(cx);
}

/// Left has one file; right has it and three more. A mirror would delete three of four.
fn lopsided(app: &TestApp) -> (std::path::PathBuf, std::path::PathBuf) {
    let (left, right) = (app.folder("few"), app.folder("many"));
    std::fs::write(left.join("keep.txt"), b"keep").unwrap();
    for name in ["keep.txt", "one.txt", "two.txt", "three.txt"] {
        std::fs::write(right.join(name), b"keep").unwrap();
    }
    let mtime = std::fs::metadata(left.join("keep.txt")).unwrap().modified().unwrap();
    std::fs::File::options().write(true).open(right.join("keep.txt")).unwrap().set_modified(mtime).unwrap();
    (left, right)
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .filter(|n| !n.starts_with(".lumiere-sync"))
        .collect();
    names.sort();
    names
}

#[gpui_kit::test]
async fn a_guard_stop_asks_and_cancel_changes_nothing(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    let (left, right) = lopsided(&app);
    save_job(cx, "risky", &left, &right, Mode::Mirror);

    let p = open_preview(&app, cx, "sync-compare-risky");
    app.click(cx, "sync-synchronize");
    assert!(app.has(cx, "guard-cancel") && app.has(cx, "guard-delete-anyway"), "the guard dialog is open");
    let said = label(&app, cx, "guard-message");
    assert!(said.contains("would delete 3 files of the 4 on the right side"), "{said}");
    assert!(said.contains("50%"), "{said}");

    app.click(cx, "guard-cancel");
    app.frame(cx);
    assert!(!app.has(cx, "guard-cancel"), "the dialog is closed");
    assert_eq!(p.read_with(cx, |p, _| p.phase()), Phase::Ready, "still on the preview");
    assert_eq!(names(&right), ["keep.txt", "one.txt", "three.txt", "two.txt"]);
    assert_eq!(sync_jobs_in_queue(&app), 0, "nothing was started");

    // Only "Delete anyway" lets the run go ahead.
    app.click(cx, "sync-synchronize");
    app.click(cx, "guard-delete-anyway");
    app.wait(cx, "the run", |_, cx| p.read(cx).phase() == Phase::Done);
    assert_eq!(names(&right), ["keep.txt"]);
    assert_eq!(names(&left), ["keep.txt"]);
    app.finish(cx);
}

#[gpui_kit::test]
async fn in_the_guard_dialog_the_keyboard_starts_on_cancel(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    let (left, right) = lopsided(&app);
    save_job(cx, "risky", &left, &right, Mode::Mirror);
    let all = ["keep.txt", "one.txt", "three.txt", "two.txt"];
    let p = open_preview(&app, cx, "sync-compare-risky");

    // Escape is Cancel.
    app.click(cx, "sync-synchronize");
    assert!(app.has(cx, "guard-delete-anyway"), "the guard dialog is open");
    app.press(cx, "escape");
    assert!(!app.has(cx, "guard-cancel"), "Escape closed the dialog");
    assert_eq!(p.read_with(cx, |p, _| p.phase()), Phase::Ready);
    assert_eq!(names(&right), all);

    // Cancel has the keyboard from the start: Enter and Space cancel too.
    for key in ["enter", "space"] {
        app.click(cx, "sync-synchronize");
        assert!(app.has(cx, "guard-delete-anyway"), "the guard dialog is open again");
        app.press(cx, key);
        assert!(!app.has(cx, "guard-cancel"), "{key} closed the dialog");
        assert_eq!(p.read_with(cx, |p, _| p.phase()), Phase::Ready, "{key} did not start the run");
    }

    // UI-17: "Delete anyway" can be reached with Tab, so the dialog works without
    // a pointer, but it is never where the keyboard starts. Reaching it deletes
    // nothing; Escape from there still cancels.
    app.click(cx, "sync-synchronize");
    assert!(app.focused(cx, "guard-cancel"), "the keyboard starts on Cancel");
    let mut reached = false;
    for _ in 0..3 {
        app.press(cx, "tab");
        if app.focused(cx, "guard-delete-anyway") {
            reached = true;
            break;
        }
    }
    assert!(reached, "Tab reaches “Delete anyway”");
    assert_eq!(p.read_with(cx, |p, _| p.phase()), Phase::Ready, "reaching it starts nothing");
    app.press(cx, "escape");
    assert!(!app.has(cx, "guard-cancel"), "Escape closed the dialog");
    assert_eq!(p.read_with(cx, |p, _| p.phase()), Phase::Ready);
    assert_eq!(names(&right), all, "nothing was deleted");
    assert_eq!(sync_jobs_in_queue(&app), 0, "nothing was started");
    app.finish(cx);
}

#[gpui_kit::test]
async fn a_scheduled_job_that_is_due_runs_once(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    let (left, right) = (app.folder("left"), app.folder("right"));
    std::fs::write(left.join("a.txt"), b"alpha").unwrap();
    let hourly = Automation { enabled: true, run_missed: true, triggers: vec![Trigger::Interval { every_secs: 3600 }] };
    let mut job = save_job(cx, "hourly", &left, &right, Mode::Mirror);
    job.automation = hourly.clone();
    let center = center(cx);
    center.update(cx, |c, cx| c.save_job(Some("hourly"), job, cx)).unwrap();
    let runs = |cx: &mut TestAppContext| center.read_with(cx, |c, _| c.automatic_runs);
    assert_eq!(runs(cx), 0);

    // Its preview is open: the schedule waits.
    let p = open_preview(&app, cx, "sync-compare-hourly");
    center.update(cx, |c, cx| c.tick(now_ms(), cx));
    assert_eq!(runs(cx), 0);
    assert!(p.read_with(cx, |p, _| p.job_name() == "hourly"));
    app.click(cx, "sync-back");

    // Never run and due: it starts, and a second check while it runs does not start it again.
    center.update(cx, |c, cx| c.tick(now_ms(), cx));
    center.update(cx, |c, cx| c.tick(now_ms(), cx));
    assert_eq!(runs(cx), 1);
    app.wait(cx, "the automatic run", |_, cx| !center.read(cx).is_running("hourly"));
    assert_eq!(std::fs::read(right.join("a.txt")).unwrap(), b"alpha");
    assert_eq!(center.read_with(cx, |c, _| c.attention("hourly").map(str::to_string)), None);
    assert!(center.read_with(cx, |c, _| c.last_run("hourly")).is_some());
    // It ran a moment ago, so it is not due for another hour.
    center.update(cx, |c, cx| c.tick(now_ms() + 60_000, cx));
    assert_eq!(runs(cx), 1);
    assert_eq!(sync_jobs_in_queue(&app), 1);

    // A due job that a guard stops changes nothing, says so on its row, and is not tried again at once.
    let (few, many) = lopsided(&app);
    let mut risky = save_job(cx, "risky", &few, &many, Mode::Mirror);
    risky.automation = hourly;
    center.update(cx, |c, cx| c.save_job(Some("risky"), risky, cx)).unwrap();
    center.update(cx, |c, cx| c.tick(now_ms() + 120_000, cx));
    assert_eq!(runs(cx), 2);
    app.wait(cx, "the stopped run", |_, cx| !center.read(cx).is_running("risky"));
    let said = center.read_with(cx, |c, _| c.attention("risky").unwrap_or_default().to_string());
    assert!(said.starts_with("The automatic run was stopped before changing anything."), "{said}");
    assert!(said.contains("would delete 3 files of the 4"), "{said}");
    assert_eq!(names(&many), ["keep.txt", "one.txt", "three.txt", "two.txt"]);
    app.click(cx, "nav-sync");
    assert_eq!(label(&app, cx, "sync-attention-risky"), said);
    center.update(cx, |c, cx| c.tick(now_ms() + 180_000, cx));
    assert_eq!(runs(cx), 2, "not retried right away");
    assert_eq!(sync_jobs_in_queue(&app), 1);
    app.finish(cx);
}

#[gpui_kit::test]
async fn the_added_settings_are_saved_and_wrong_values_are_named(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    app.click(cx, "nav-settings");
    for id in ["retries", "memory", "segment-threshold", "schedule-add"] {
        assert!(app.with(cx, |window, _| window.try_find(id).is_some()), "{id} is on the page");
    }
    // Retries sits near the top of the page; type into it like a person would.
    app.click(cx, "retries");
    app.press(cx, if cfg!(target_os = "macos") { "cmd-a" } else { "ctrl-a" });
    app.type_text(cx, "70");
    app.click(cx, "settings-save");
    assert_eq!(label(&app, cx, "settings-message"), "Retries must be a whole number from 0 to 50.");
    app.click(cx, "retries");
    app.press(cx, if cfg!(target_os = "macos") { "cmd-a" } else { "ctrl-a" });
    app.type_text(cx, "7");
    // A speed-limit rule: the row appears; an incomplete one is refused by name.
    let page = app.shell.read_with(cx, |shell, _| shell.settings.clone());
    app.with(cx, |window, cx| page.update(cx, |page, cx| page.add_rule(window, cx)));
    app.frame(cx);
    // The rule's row is further down the page: turn the wheel over the form.
    app.with(cx, |window, cx| {
        let down = gpui_kit::ScrollDelta::Pixels(gpui_kit::point(gpui_kit::px(0.), gpui_kit::px(-360.)));
        window.scroll("retries", down, cx);
    });
    app.frame(cx);
    for id in ["schedule-0-day-0", "schedule-0-from", "schedule-0-to", "schedule-0-down", "schedule-0-up"] {
        assert!(app.with(cx, |window, _| window.try_find(id).is_some()), "{id} is on the page");
    }
    app.click(cx, "schedule-0-from");
    app.type_text(cx, "08:00");
    app.click(cx, "settings-save");
    assert_eq!(label(&app, cx, "settings-message"), "Every speed-limit rule needs at least one day.");
    app.click(cx, "schedule-0-day-0");
    app.click(cx, "schedule-0-day-6");
    app.click(cx, "schedule-0-to");
    app.type_text(cx, "24:00");
    app.click(cx, "schedule-0-down");
    app.type_text(cx, "1M");
    app.click(cx, "settings-save");
    assert!(label(&app, cx, "settings-message").starts_with("Saved."), "{}", label(&app, cx, "settings-message"));

    let saved = ls_config::Settings::load(&app.core.paths).unwrap();
    assert_eq!(saved.transfers.retries, 7);
    assert_eq!(
        saved.transfers.schedule,
        [LimitRule { days: vec![0, 6], from_min: 480, to_min: 1440, down_bps: 1024 * 1024, up_bps: 0 }]
    );
    // The engine follows the rule that is in force at this moment.
    let now = {
        use chrono::{Datelike as _, Timelike as _};
        let n = chrono::Local::now();
        (n.weekday().num_days_from_monday() as u8, (n.hour() * 60 + n.minute()) as u16)
    };
    assert_eq!(app.core.engine.settings().limit_down_bps, saved.limits_at(now.0, now.1).0);
    app.finish(cx);
}

#[gpui_kit::test]
async fn a_copied_link_is_offered_but_never_started(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    let copy = |cx: &mut TestAppContext, text: &str| {
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(text.to_string()));
    };
    let activate = |cx: &mut TestAppContext| {
        let shell = app.shell.clone();
        app.with(cx, |window, cx| shell.update(cx, |shell, cx| shell.check_clipboard(window, cx)));
        app.frame(cx);
    };
    let offered = |cx: &mut TestAppContext| {
        app.shell.read_with(cx, |shell, cx| shell.downloads.read(cx).offered().map(str::to_string))
    };
    // Off by default: nothing is looked at.
    copy(cx, "https://example.com/first.zip");
    activate(cx);
    assert_eq!(offered(cx), None);

    cx.update(|cx| {
        crate::bridge::Shared::get(cx).update(cx, |s, cx| s.update_settings(cx, |s| s.downloads.clipboard_watch = true))
    })
    .unwrap();
    activate(cx);
    assert_eq!(offered(cx).as_deref(), Some("https://example.com/first.zip"));
    app.click(cx, "nav-downloads");
    assert_eq!(label(&app, cx, "clipboard-hint"), "You copied a link: https://example.com/first.zip");
    // Taking the offer only fills the field.
    app.click(cx, "clipboard-use");
    assert!(!app.has(cx, "clipboard-hint"));
    assert!(app.core.rt.block_on(app.core.session.jobs()).unwrap().is_empty(), "nothing was started");
    // The same link is not offered twice; text that is not a link is ignored; a new link is offered.
    activate(cx);
    assert_eq!(offered(cx), None);
    copy(cx, "just some words");
    activate(cx);
    assert_eq!(offered(cx), None);
    copy(cx, "https://example.com/second.zip");
    activate(cx);
    assert_eq!(offered(cx).as_deref(), Some("https://example.com/second.zip"));
    app.click(cx, "clipboard-dismiss");
    assert_eq!(offered(cx), None);
    assert!(app.core.rt.block_on(app.core.session.jobs()).unwrap().is_empty());
    app.finish(cx);
}

#[gpui_kit::test]
async fn a_download_handed_over_by_another_program_shows_up(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    app.frame(cx);
    // What the browser helper or `lsync get` sends. A download that fails before the window sees it
    // is reported as failed instead of as added.
    let (_server, address) = app.silent_server();
    let command = ls_ipc::Command::AddDownload {
        url: Box::new(ls_engine::UrlSource { url: format!("http://{address}/handed-over.bin"), ..Default::default() }),
        dir: Some(app.folder("downloads").display().to_string()),
    };
    let queue = cx.update(|cx| crate::queue::SharedQueue::get(cx));
    let arrived = std::rc::Rc::new(std::cell::Cell::new(0));
    let count = arrived.clone();
    let _watch = cx.update(|cx| {
        cx.subscribe(&queue, move |_, event: &crate::queue::QueueEvent, _| {
            if matches!(event, crate::queue::QueueEvent::DownloadArrived(_)) {
                count.set(count.get() + 1);
            }
        })
    });
    let id = match app.core.rt.block_on(app.core.session.call(command)).unwrap() {
        ls_ipc::Reply::Id { id } => id,
        other => panic!("unexpected reply: {other:?}"),
    };
    app.wait(cx, "the download to reach the window", |_, _| arrived.get() == 1);
    app.click(cx, "nav-downloads");
    app.frame(cx);
    assert!(queue.read_with(cx, |q, _| q.state.job(id).is_some()));
    assert!(app.has(cx, "queue-summary"));
    assert_eq!(arrived.get(), 1, "announced once");
    app.finish(cx);
}

#[gpui_kit::test]
async fn the_busy_window_says_why_and_offers_quit(cx: &mut TestAppContext) {
    let task = cx.update(|cx| {
        gpui_kit::init(cx);
        crate::open_busy_window(crate::busy_text(4242), cx)
    });
    let (window, _) = task.await.unwrap();
    cx.run_until_parked();
    let (said, quit) = cx
        .update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let said = window.find("busy-message").label().unwrap_or_default().to_string();
            (said, window.try_find("busy-quit").is_some())
        })
        .unwrap();
    assert!(said.starts_with("Lumiere Sync is busy in another program (lsync, process 4242)"), "{said}");
    assert!(quit, "there is a Quit button");
}

/// A FreeFileSync file is imported from the page; what it cannot carry over is said, and the job
/// can be compared right away.
#[gpui_kit::test]
async fn a_freefilesync_job_is_imported_from_the_page(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    let (from, to) = (app.folder("from"), app.folder("to"));
    std::fs::write(from.join("letter.txt"), b"x").unwrap();
    let file = from.parent().unwrap().join("Weekly.ffs_gui");
    let xml = format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<FreeFileSync XmlType="GUI" XmlFormat="23">
  <Compare><Variant>TimeAndSize</Variant></Compare>
  <Synchronize>
    <Differences LeftOnly="right" LeftNewer="right" RightNewer="none" RightOnly="none"/>
    <DeletionPolicy>RecycleBin</DeletionPolicy>
  </Synchronize>
  <FolderPairs><Pair><Left>{}</Left><Right>{}</Right></Pair></FolderPairs>
  <PostSyncCommand Condition="Completion">shutdown /s</PostSyncCommand>
</FreeFileSync>"#,
        from.display(),
        to.display()
    );
    std::fs::write(&file, &xml).unwrap();
    app.click(cx, "nav-sync");
    app.click(cx, "ffs-path");
    app.type_text(cx, &file.display().to_string());
    app.click(cx, "ffs-import");
    let said = label(&app, cx, "sync-message");
    assert!(said.contains("Imported 1 job") && said.contains("“Weekly”"), "{said}");
    assert!(app.has(cx, "ffs-note-0"), "the command after the sync is not taken over, and that is said");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), xml);
    app.click(cx, "sync-compare-Weekly");
    app.wait(cx, "the comparison", |window, _| window.try_find("sync-synchronize").is_some());
    app.click(cx, "sync-synchronize");
    app.wait(cx, "the copy", |_, _| to.join("letter.txt").exists());
    app.finish(cx);
}
