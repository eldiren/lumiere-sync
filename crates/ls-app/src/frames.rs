//! Frame times of the real window (spec §12.1, "UI during 1,000 queued
//! transfers"). Built only with the cargo feature `frame-log` and active only
//! when `LSYNC_FRAME_LOG` names the file to write; `lsync-bench app-frames`
//! uses it.
//!
//! The Queue page is shown and redrawn for every frame. What is recorded is
//! the time from one frame to the next on the main thread, so anything that
//! holds the main thread up shows as a long frame.

use crate::shell::{Page, Shell};
use gpui_kit::{Entity, Window};
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

/// Left out at the start: the window opens and the first jobs are handed in.
const WARM_UP: Duration = Duration::from_secs(10);
const MEASURED: Duration = Duration::from_secs(30);

struct Log {
    file: PathBuf,
    started: Instant,
    last: Option<Instant>,
    frame_ms: Vec<f64>,
}

pub fn start(shell: &Entity<Shell>, window: &mut Window) {
    let Some(file) = std::env::var_os("LSYNC_FRAME_LOG").filter(|f| !f.is_empty()) else { return };
    let log = Log { file: file.into(), started: Instant::now(), last: None, frame_ms: vec![] };
    next(shell.clone(), Rc::new(RefCell::new(log)), window);
}

fn next(shell: Entity<Shell>, log: Rc<RefCell<Log>>, window: &mut Window) {
    window.on_next_frame(move |window, cx| {
        let now = Instant::now();
        let done = {
            let mut l = log.borrow_mut();
            let running = now - l.started;
            if let Some(last) = l.last.replace(now)
                && running >= WARM_UP
            {
                l.frame_ms.push((now - last).as_secs_f64() * 1000.0);
            }
            running >= WARM_UP + MEASURED
        };
        if done {
            let l = log.borrow();
            let text = serde_json::json!({ "frame_ms": l.frame_ms }).to_string();
            if let Err(e) = std::fs::write(&l.file, text) {
                eprintln!("the frame log could not be written: {e}");
            }
            return;
        }
        shell.update(cx, |shell, cx| shell.show_page(Page::Queue, cx));
        // Every view is drawn again, not only the parts that changed.
        window.refresh();
        next(shell, log, window);
    });
}
