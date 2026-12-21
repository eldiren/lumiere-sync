//! The queue with many jobs, a job that is rolling back, a real download over
//! several connections from a slow server on this computer, the filter and
//! Escape, and the file lists after a sync run (UI-1, UI-7, UI-8, UI-17).

use crate::files::table::Side;
use crate::queue::SharedQueue;
use crate::ui_tests::TestApp;
use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{App, TestAppContext};
use ls_backends::LocalBackend;
use ls_engine::{Dest, Event, JobId, JobKind, JobSpec, JobState, JobView, Location};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

const MODIFIER: &str = if cfg!(target_os = "macos") { "cmd" } else { "ctrl" };

fn key(rest: &str) -> String {
    format!("{MODIFIER}-{rest}")
}

fn at(path: &Path) -> Location {
    Location::local(LocalBackend::vpath_for(path).unwrap())
}

/// A job as the engine would describe it, for a list that only has to be drawn.
fn described(id: JobId, state: JobState) -> JobView {
    JobView {
        rolling_back: false,
        link_expired: false,
        queue_position: None,
        id,
        kind: JobKind::Copy,
        label: format!("made-up job {id}"),
        state,
        created_ms: 1,
        finished_ms: None,
        error: None,
        total_items: 3,
        done_items: 1,
        failed_items: 0,
        skipped_items: 0,
        total_bytes: 3 << 20,
        done_bytes: 1 << 20,
        scan_done: true,
        move_method: None,
        rate_bps: 0.0,
        spec: JobSpec::copy(
            vec![Location::local(ls_vfs::VPath::root())],
            Dest::Into(Location::local(ls_vfs::VPath::root())),
        ),
    }
}

/// Put described jobs into the window's picture of the queue, as events of the engine would.
fn show_jobs(cx: &mut TestAppContext, jobs: Vec<JobView>) {
    let queue = cx.update(|cx| SharedQueue::get(cx));
    queue.update(cx, |q, cx| {
        for job in jobs {
            q.state.apply(Event::Job(Box::new(job)));
        }
        cx.notify();
    });
}

fn drawn_job_rows(app: &TestApp, cx: &mut TestAppContext) -> usize {
    app.with(cx, |window, _| {
        window
            .elements()
            .iter()
            .filter(|e| e.path().last().is_some_and(|id| format!("{id:?}").contains("job-row-")))
            .count()
    })
}

#[gpui_kit::test]
async fn a_long_queue_is_all_there_and_the_keyboard_selection_stays_in_view(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    // The first list of the engine has arrived before the made-up jobs are added.
    app.frame(cx);
    std::thread::sleep(Duration::from_millis(100));
    app.frame(cx);
    show_jobs(cx, (1..=1000).map(|id| described(id, JobState::Queued)).collect());
    app.press(cx, &key("2"));
    app.frame(cx);
    let summary = app.label(cx, "queue-summary").unwrap();
    assert!(summary.starts_with("1000 in progress or waiting"), "{summary}");
    // Only what is on screen (and a little around it) is built.
    let drawn = drawn_job_rows(&app, cx);
    assert!((3..120).contains(&drawn), "{drawn} rows are built for 1000 jobs");
    assert!(app.has(cx, "job-row-1") && !app.has(cx, "job-row-1000"));

    let list = app.shell.read_with(cx, |shell, _| shell.queue_list());
    let selected = |cx: &mut TestAppContext| list.read_with(cx, |l, cx| l.selected_job(cx).map(|j| j.id));
    let in_view = |app: &TestApp, cx: &mut TestAppContext| {
        app.frame(cx);
        list.read_with(cx, |l, _| l.selected_is_on_screen())
    };
    app.tab_to(cx, "job-list");
    // End: the last of all the jobs, not the last of a first few hundred.
    app.press(cx, "end");
    assert_eq!(selected(cx), Some(1000));
    assert_eq!(in_view(&app, cx), Some(true), "the list scrolled to the selected job");
    assert!(app.has(cx, "job-row-1000") && !app.has(cx, "job-row-1"));
    assert_eq!(app.label(cx, "job-row-1000").as_deref(), Some("made-up job 1000, Waiting"));
    // There and back again: rows drawn before do not mislead the jump.
    app.press(cx, "home");
    assert_eq!(in_view(&app, cx), Some(true));
    app.press(cx, "end");
    assert_eq!(in_view(&app, cx), Some(true));
    // Up from there, one by one, past what was on screen.
    for step in 1..=40 {
        app.press(cx, "up");
        assert_eq!(selected(cx), Some(1000 - step));
        assert_eq!(in_view(&app, cx), Some(true), "after {step} steps up");
    }
    app.press(cx, "home");
    assert_eq!(selected(cx), Some(1));
    assert_eq!(in_view(&app, cx), Some(true));
    for step in 1..=40 {
        app.press(cx, "down");
        assert_eq!(selected(cx), Some(1 + step));
        assert_eq!(in_view(&app, cx), Some(true), "after {step} steps down");
    }
    assert!(drawn_job_rows(&app, cx) < 120);
    app.finish(cx);
}

#[gpui_kit::test]
async fn a_job_that_is_rolling_back_is_shown_as_that_with_nothing_to_resume(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    app.frame(cx);
    std::thread::sleep(Duration::from_millis(100));
    app.frame(cx);
    let mut rolling = described(7, JobState::Running);
    rolling.kind = JobKind::Move;
    rolling.error = Some("Rolling back".into());
    rolling.rolling_back = true;
    let mut paused = described(8, JobState::Paused);
    paused.error = None;
    show_jobs(cx, vec![rolling, paused]);
    app.press(cx, &key("2"));
    app.frame(cx);

    assert_eq!(app.label(cx, "job-row-7").as_deref(), Some("made-up job 7, Rolling back"));
    assert_eq!(
        app.label(cx, "job-7-rolling-back").as_deref(),
        Some(
            "Putting the files back where they were. This goes on by itself, also after the app is restarted; there is nothing to resume."
        )
    );
    for button in ["job-7-resume", "job-7-pause", "job-7-cancel", "job-7-retry"] {
        assert!(!app.has(cx, button), "{button} is not offered while the job rolls back");
    }
    assert!(!app.has(cx, "job-7-error"), "the note is a state, not an error");
    // The paused job beside it has its Resume as always.
    assert!(app.has(cx, "job-8-resume"));

    // The key for pause and resume says why nothing happens instead of sending a command.
    app.click(cx, "job-row-7");
    app.press(cx, "space");
    app.frame(cx);
    let toasts = app.with(cx, |window, cx| gpui_kit::component::WindowExt::notifications(window, cx).len());
    assert_eq!(toasts, 1, "the key explains itself");
    // The details say the same state.
    app.press(cx, "i");
    app.wait(cx, "the detail view", |window, _| window.try_find("inspect-close").is_some());
    let first = app.label(cx, "inspect-line-0").unwrap();
    assert!(first.contains("rolling back"), "{first}");
    app.press(cx, "escape");
    app.finish(cx);
}

#[gpui_kit::test]
async fn a_job_is_dragged_to_another_place_in_the_queue(cx: &mut TestAppContext) {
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
    app.wait(cx, "a question", |_, cx| !SharedQueue::get(cx).read(cx).state.questions().is_empty());
    let (mut quiet, mut escapes) = (0, 0);
    while quiet < 20 {
        app.frame(cx);
        if app.with(cx, gpui_kit::component::WindowExt::has_active_dialog) {
            assert!(escapes < 12, "Escape does not put the question dialogs away");
            app.press(cx, "escape");
            escapes += 1;
            quiet = 0;
        } else {
            std::thread::sleep(Duration::from_millis(25));
            quiet += 1;
        }
    }
    let engine_order = |app: &TestApp| -> Vec<JobId> {
        let jobs = app.core.rt.block_on(app.core.session.jobs()).unwrap();
        jobs.iter().filter(|j| !j.state.is_finished()).map(|j| j.id).collect()
    };
    assert_eq!(engine_order(&app), ids);
    app.press(cx, &key("2"));
    app.frame(cx);

    // The last job is dropped on the first: it goes before it.
    let (from, onto) = (format!("job-row-{}", ids[2]), format!("job-row-{}", ids[0]));
    app.with(cx, |window, cx| window.drag_to(from, onto, cx));
    let want = vec![ids[2], ids[0], ids[1]];
    app.wait(cx, "the engine to have the new order", |_, _| engine_order(&app) == want);
    app.wait(cx, "the list to be in that order", |_, cx| {
        let drawn: Vec<JobId> = SharedQueue::get(cx).read(cx).state.jobs().map(|j| j.id).collect();
        drawn == want
    });
    let list = app.shell.read_with(cx, |shell, _| shell.queue_list());
    assert_eq!(list.read_with(cx, |l, cx| l.selected_job(cx).map(|j| j.id)), Some(ids[2]), "the moved job is selected");
    // Dropped on itself, nothing changes.
    let row = format!("job-row-{}", ids[0]);
    app.with(cx, |window, cx| window.drag_to(row.clone(), row, cx));
    app.frame(cx);
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(engine_order(&app), want);

    for id in ids {
        app.core.rt.block_on(app.core.session.call(ls_ipc::Command::Cancel { id })).unwrap();
    }
    app.finish(cx);
}

#[gpui_kit::test]
async fn escape_takes_the_filter_away(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    let dir = app.folder("mixed");
    for name in ["a.txt", "b.txt", "c.jpg"] {
        std::fs::write(dir.join(name), b"x").unwrap();
    }
    app.open_folder(cx, Side::Left, &dir);
    let filter = |app: &TestApp, cx: &mut TestAppContext| {
        app.shell.read_with(cx, |shell, cx| shell.files.read(cx).pane(Side::Left).read(cx).filter_text(cx))
    };
    app.click(cx, "left-row-a.txt");
    // In the filter box: Escape empties it and the keyboard is back in the list.
    app.press(cx, &key("f"));
    assert!(app.focused(cx, "left-filter"));
    app.type_text(cx, "*.txt");
    app.frame(cx);
    assert_eq!(app.names(cx, Side::Left), ["a.txt", "b.txt"]);
    app.press(cx, "escape");
    app.frame(cx);
    assert_eq!(filter(&app, cx), "");
    assert_eq!(app.names(cx, Side::Left), ["a.txt", "b.txt", "c.jpg"]);
    assert!(!app.focused(cx, "left-filter"), "the keyboard went back to the list");

    // In the list: Enter leaves the filter in place, Escape takes it away and keeps what is selected.
    app.press(cx, &key("f"));
    app.type_text(cx, "*.jpg");
    app.press(cx, "enter");
    app.frame(cx);
    assert_eq!(app.names(cx, Side::Left), ["c.jpg"]);
    assert!(!app.focused(cx, "left-filter"));
    assert_eq!(app.selected(cx, Side::Left), ["c.jpg"]);
    app.press(cx, "escape");
    app.frame(cx);
    assert_eq!(filter(&app, cx), "");
    assert_eq!(app.names(cx, Side::Left), ["a.txt", "b.txt", "c.jpg"]);
    assert_eq!(app.selected(cx, Side::Left), ["c.jpg"], "taking the filter away does not drop the selection");
    app.finish(cx);
}

#[gpui_kit::test]
async fn the_file_lists_follow_a_sync_run(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    let (left, right) = (app.folder("left"), app.folder("right"));
    std::fs::create_dir_all(left.join("sub")).unwrap();
    std::fs::create_dir_all(right.join("sub")).unwrap();
    std::fs::write(left.join("a.txt"), b"alpha").unwrap();
    std::fs::write(left.join("sub").join("b.txt"), b"beta").unwrap();
    // One list shows the top of the right side, the other a folder inside it.
    app.open_folder(cx, Side::Right, &right);
    app.open_folder(cx, Side::Left, &right.join("sub"));
    assert_eq!(app.names(cx, Side::Right), ["sub"]);
    assert_eq!(app.names(cx, Side::Left), Vec::<String>::new());

    let mut job = ls_sync::SyncJob::new("mirror", at(&left), at(&right), ls_sync::Mode::Mirror);
    job.deleted = ls_sync::DeletionPolicy::Permanent;
    let center = cx.update(|cx| crate::sync::center::SharedSync::get(cx));
    center.update(cx, |c, cx| c.save_job(None, job, cx)).unwrap();
    app.click(cx, "nav-sync");
    app.click(cx, "sync-compare-mirror");
    app.wait(cx, "the comparison", |window, _| window.try_find("sync-synchronize").is_some());
    app.click(cx, "sync-synchronize");
    app.wait(cx, "the run", |_, _| right.join("sub").join("b.txt").exists() && right.join("a.txt").exists());

    // Nobody pressed Refresh: both lists show what the run wrote.
    app.wait(cx, "the list at the top of the right side", |_, cx| {
        let pane = app.shell.read(cx).files.read(cx).pane(Side::Right).read(cx);
        !pane.is_loading() && pane.names(cx) == ["sub", "a.txt"]
    });
    app.wait(cx, "the list inside it", |_, cx| {
        let pane = app.shell.read(cx).files.read(cx).pane(Side::Left).read(cx);
        !pane.is_loading() && pane.names(cx) == ["b.txt"]
    });
    app.finish(cx);
}

/// What the slow server saw.
#[derive(Default)]
struct Served {
    open_now: AtomicUsize,
    most_at_once: AtomicUsize,
    ranges: std::sync::Mutex<Vec<(u64, u64)>>,
}

struct Open(Arc<Served>);

impl Drop for Open {
    fn drop(&mut self) {
        self.0.open_now.fetch_sub(1, Ordering::SeqCst);
    }
}

fn byte_at(position: u64) -> u8 {
    (position % 251) as u8
}

/// A web server on this computer that gives out one file of `size` bytes, in
/// ranges, at `bytes_per_second` on every connection.
fn serve_slowly(app: &TestApp, size: u64, bytes_per_second: u64) -> (String, Arc<Served>) {
    use axum::body::{Body, Bytes};
    use axum::http::{HeaderMap, StatusCode, header};
    use axum::response::Response;
    const CHUNK: u64 = 8 << 10;
    let rt = app.core.rt.clone();
    let listener = rt.block_on(tokio::net::TcpListener::bind("127.0.0.1:0")).unwrap();
    let url = format!("http://{}/film.bin", listener.local_addr().unwrap());
    let served = Arc::new(Served::default());
    let seen = served.clone();
    let router = axum::Router::new().route(
        "/film.bin",
        axum::routing::get(move |headers: HeaderMap| {
            let seen = seen.clone();
            async move {
                let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok()).and_then(|v| {
                    let (from, to) = v.strip_prefix("bytes=")?.split_once('-')?;
                    let from: u64 = from.parse().ok()?;
                    let to = if to.is_empty() { size } else { to.parse::<u64>().ok()? + 1 };
                    (from < to && to <= size).then_some((from, to))
                });
                let (from, to) = range.unwrap_or((0, size));
                seen.ranges.lock().unwrap().push((from, to));
                let now = seen.open_now.fetch_add(1, Ordering::SeqCst) + 1;
                seen.most_at_once.fetch_max(now, Ordering::SeqCst);
                let open = Open(seen.clone());
                let body = futures::stream::unfold((from, open), move |(at, open)| async move {
                    if at >= to {
                        return None;
                    }
                    let n = CHUNK.min(to - at);
                    tokio::time::sleep(Duration::from_millis(n * 1000 / bytes_per_second)).await;
                    let chunk: Vec<u8> = (at..at + n).map(byte_at).collect();
                    Some((Ok::<_, std::io::Error>(Bytes::from(chunk)), (at + n, open)))
                });
                let mut response = Response::builder()
                    .header(header::ACCEPT_RANGES, "bytes")
                    .header(header::ETAG, "\"one-version\"")
                    .header(header::CONTENT_LENGTH, to - from);
                response = if range.is_some() {
                    response
                        .status(StatusCode::PARTIAL_CONTENT)
                        .header(header::CONTENT_RANGE, format!("bytes {from}-{}/{size}", to - 1))
                } else {
                    response.status(StatusCode::OK)
                };
                response.body(Body::from_stream(body)).unwrap()
            }
        }),
    );
    rt.spawn(async move { axum::serve(listener, router).await.unwrap() });
    (url, served)
}

#[gpui_kit::test]
async fn a_real_download_over_several_connections_is_shown_part_by_part(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    // Files over 1 MiB are fetched in parts (the smallest the setting allows).
    cx.update(|cx| {
        crate::bridge::Shared::get(cx)
            .update(cx, |s, cx| s.update_settings(cx, |s| s.transfers.segment_threshold_mib = 1))
    })
    .unwrap();
    // 8 MiB at 128 KiB/s on each connection: a minute on one connection.
    const SIZE: u64 = 8 << 20;
    let (url, served) = serve_slowly(&app, SIZE, 128 << 10);
    let dir = app.folder("downloads");
    let command = ls_ipc::Command::AddDownload {
        url: Box::new(ls_engine::UrlSource { url, ..Default::default() }),
        dir: Some(dir.display().to_string()),
    };
    let id = match app.core.rt.block_on(app.core.session.call(command)).unwrap() {
        ls_ipc::Reply::Id { id } => id,
        other => panic!("unexpected reply: {other:?}"),
    };

    // What the engine reports reaches the window: several connections, each on its own part.
    app.wait(cx, "progress with several connections", |_, cx| {
        SharedQueue::get(cx)
            .read(cx)
            .live_of(id)
            .iter()
            .any(|p| p.connections >= 2 && p.segments.iter().filter(|s| s.active).count() >= 2 && p.bytes_done > 0)
    });
    let live = cx.update(|cx| SharedQueue::get(cx).read(cx).live_of(id).first().map(|l| (*l).clone()).unwrap());
    assert_eq!(live.size, SIZE);
    assert_eq!(live.strategy, ls_engine::Strategy::Segmented, "{live:?}");
    // The server agrees that this is real: more than one request was being answered at once.
    assert!(served.most_at_once.load(Ordering::SeqCst) >= 2, "{:?}", served.ranges.lock().unwrap());

    // The detail view of the job shows it, and follows it.
    app.press(cx, &key("3"));
    app.frame(cx);
    app.click(cx, &format!("job-row-{id}"));
    app.press(cx, "i");
    app.wait(cx, "the detail view", |window, _| window.try_find("inspect-close").is_some());
    let lines = |app: &TestApp, cx: &mut TestAppContext| -> Vec<String> {
        app.with(cx, |window, _| {
            (0..40)
                .filter_map(|n| {
                    window.try_find(format!("inspect-line-{n}")).and_then(|e| e.label().map(|l| l.to_string()))
                })
                .collect()
        })
    };
    app.wait(cx, "the parts in the detail view", |window, _| {
        (0..40).any(|n| {
            window
                .try_find(format!("inspect-line-{n}"))
                .and_then(|e| e.label().map(|l| l.starts_with("Connection 2: ")))
                .unwrap_or(false)
        })
    });
    let first = lines(&app, cx);
    let transport = first.iter().find(|l| l.starts_with("Transport: ")).unwrap_or_else(|| panic!("{first:#?}"));
    assert!(transport.contains(" connections now, ") && transport.contains("/s"), "{transport}");
    let connections =
        transport.split(". ").nth(1).and_then(|t| t.split(' ').next()).and_then(|n| n.parse::<usize>().ok());
    assert!(connections.is_some_and(|n| n >= 2), "{transport}");
    let map = first.iter().find(|l| l.starts_with("Map: ")).unwrap_or_else(|| panic!("{first:#?}"));
    assert!(map.contains('>'), "parts are in progress: {map}");
    let parts = first.iter().filter(|l| l.starts_with("Connection ")).count();
    assert!(parts >= 2, "{first:#?}");
    assert!(first.iter().any(|l| l.starts_with("film.bin: ") && l.contains(" of 8.0 MiB")), "{first:#?}");
    // It is live: a little later the lines have moved on.
    let before = live.bytes_done;
    app.wait(cx, "more bytes", |_, cx| {
        SharedQueue::get(cx).read(cx).live_of(id).iter().any(|p| p.bytes_done >= before + (256 << 10))
    });
    app.wait(cx, "the detail view to follow", |window, _| {
        let now: Vec<String> = (0..40)
            .filter_map(|n| window.try_find(format!("inspect-line-{n}")).and_then(|e| e.label().map(|l| l.to_string())))
            .collect();
        now != first && now.iter().any(|l| l.starts_with("Connection 2: "))
    });
    app.press(cx, "escape");

    app.core.rt.block_on(app.core.session.call(ls_ipc::Command::Cancel { id })).unwrap();
    app.wait(cx, "the download to stop", |_, cx| {
        SharedQueue::get(cx).read(cx).state.job(id).is_none_or(|j| j.state.is_finished())
    });
    app.wait(cx, "the connections to close", |_, _| served.open_now.load(Ordering::SeqCst) == 0);
    app.finish(cx);
}

/// The state of a job as the window knows it.
fn state_of(cx: &App, id: JobId) -> Option<JobState> {
    SharedQueue::get(cx).read(cx).state.jobs().into_iter().find(|j| j.id == id).map(|j| j.state)
}

#[gpui_kit::test]
async fn the_buttons_of_a_job_pause_resume_cancel_and_retry_it(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    const SIZE: u64 = 3 << 20;
    let (url, _served) = serve_slowly(&app, SIZE, 1 << 20);
    let dir = app.folder("downloads");
    let add = |app: &TestApp, url: &str| {
        let command = ls_ipc::Command::AddDownload {
            url: Box::new(ls_engine::UrlSource { url: url.into(), ..Default::default() }),
            dir: Some(dir.display().to_string()),
        };
        match app.core.rt.block_on(app.core.session.call(command)).unwrap() {
            ls_ipc::Reply::Id { id } => id,
            other => panic!("unexpected reply: {other:?}"),
        }
    };
    app.click(cx, "nav-queue");
    let id = add(&app, &url);
    app.wait(cx, "some bytes", |_, cx| SharedQueue::get(cx).read(cx).live_of(id).iter().any(|p| p.bytes_done > 0));

    app.click(cx, &format!("job-{id}-pause"));
    app.wait(cx, "the pause", |_, cx| state_of(cx, id) == Some(JobState::Paused));
    assert!(!app.has(cx, &format!("job-{id}-pause")), "a paused job offers Resume instead");
    app.click(cx, &format!("job-{id}-resume"));
    app.wait(cx, "the download to finish", |_, cx| state_of(cx, id) == Some(JobState::Done));
    let got = std::fs::read(dir.join("film.bin")).unwrap();
    assert!(got.len() as u64 == SIZE && got.iter().enumerate().all(|(i, b)| *b == byte_at(i as u64)));
    std::fs::remove_file(dir.join("film.bin")).unwrap();

    // Cancelled: no file and no partial file stays behind.
    let id = add(&app, &url);
    app.wait(cx, "some bytes", |_, cx| SharedQueue::get(cx).read(cx).live_of(id).iter().any(|p| p.bytes_done > 0));
    app.click(cx, &format!("job-{id}-cancel"));
    app.wait(cx, "the job to be cancelled", |_, cx| state_of(cx, id) == Some(JobState::Cancelled));
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);

    // A copy that fails because its source is missing works once the file is back.
    let (from, to) = (app.folder("from"), app.folder("to"));
    std::fs::write(from.join("a.txt"), b"a").unwrap();
    let action = ls_engine::Action::Copy { from: at(&from.join("b.txt")), to: at(&to.join("b.txt")), size: 1 };
    let spec = ls_engine::JobSpec::batch("Copy b.txt", vec![(0, action)]);
    let id = app.core.rt.block_on(app.core.engine.submit(spec)).unwrap();
    app.wait(cx, "the failure", |_, cx| state_of(cx, id) == Some(JobState::Failed));
    std::fs::write(from.join("b.txt"), b"b").unwrap();
    app.click(cx, &format!("job-{id}-retry"));
    app.wait(cx, "the retry", |_, cx| state_of(cx, id) == Some(JobState::Done));
    assert_eq!(std::fs::read(to.join("b.txt")).unwrap(), b"b");
    app.finish(cx);
}

/// A row is as wide as the list, however long the texts in it are: with a
/// long error the buttons of a failed job were outside the window.
#[gpui_kit::test]
async fn long_texts_do_not_push_the_buttons_of_a_job_out_of_the_window(cx: &mut TestAppContext) {
    let app = TestApp::start(cx).await;
    app.click(cx, "nav-queue");
    let long = "a very long explanation that does not fit on one line ".repeat(12);
    let mut failed = described(1, JobState::Failed);
    (failed.error, failed.failed_items) = (Some(long.clone()), 2);
    let mut named = described(2, JobState::PartlyFailed);
    (named.label, named.error) = (long.replace(' ', "_"), Some(long.replace(' ', "_")));
    show_jobs(cx, vec![failed, named, described(3, JobState::Paused)]);
    app.frame(cx);
    let bounds = |cx: &mut TestAppContext, id: &str| app.with(cx, |w, _| w.find(id.to_string()).bounds());
    let list = bounds(cx, "job-list");
    for id in
        ["job-1-retry", "job-1-remove", "job-1-details", "job-1-error", "job-2-retry", "job-2-details", "job-3-resume"]
    {
        let b = bounds(cx, id);
        assert!(b.right() <= list.right() && b.left() >= list.left(), "{id}: {b:?} outside {list:?}");
    }
    let widths = [1, 2, 3].map(|n| bounds(cx, &format!("job-row-{n}")).size.width);
    assert!(widths.iter().all(|w| *w == widths[0]), "{widths:?}");
    app.finish(cx);
}
