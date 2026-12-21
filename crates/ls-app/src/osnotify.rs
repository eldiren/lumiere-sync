//! Notifications of the operating system (UI-18), for when the window is not
//! in front: one per job, and one summary when several things happen at once.

use crate::format::{items, kind_label};
use ls_engine::{JobId, JobState, JobView};
use std::collections::HashSet;

/// Things that happen within this long are told in one notification.
pub const WINDOW_MS: i64 = 2000;

/// Shows a notification outside the window.
pub trait Notifier: Send + Sync {
    fn show(&self, title: &str, body: &str);
}

/// The notification service of the operating system.
pub struct SystemNotifier;

impl Notifier for SystemNotifier {
    fn show(&self, title: &str, body: &str) {
        let (title, body) = (title.to_string(), body.to_string());
        // The service may take a moment; the window must not wait for it.
        std::thread::spawn(move || {
            // No application id is set: on Windows a toast then appears under the
            // system's own PowerShell entry, which needs no registration or shortcut.
            let shown = notify_rust::Notification::new().appname("Lumiere Sync").summary(&title).body(&body).show();
            match shown {
                Ok(_) => crate::debug_log!("the system accepted a notification"),
                Err(e) => crate::debug_log!("the system notification could not be shown: {e}"),
            }
        });
    }
}

/// Shows nothing (tests, and before the real one is attached).
pub struct Silent;

impl Notifier for Silent {
    fn show(&self, _: &str, _: &str) {}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Done,
    /// Finished, but this many items did not go through.
    PartlyFailed(u64),
    Failed(Option<String>),
    /// A question is waiting; the text is its title.
    NeedsAnswer(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note {
    pub job: JobId,
    pub label: String,
    pub outcome: Outcome,
}

fn name_of(job: &JobView) -> String {
    if job.label.is_empty() { kind_label(job.kind).to_string() } else { job.label.clone() }
}

impl Note {
    /// A job that ended. Jobs the person cancelled are not news.
    pub fn finished(job: &JobView) -> Option<Note> {
        let outcome = match job.state {
            JobState::Done => Outcome::Done,
            JobState::PartlyFailed => Outcome::PartlyFailed(job.failed_items),
            JobState::Failed => Outcome::Failed(job.error.clone()),
            _ => return None,
        };
        Some(Note { job: job.id, label: name_of(job), outcome })
    }

    pub fn needs_answer(job: JobId, label: String, question: String) -> Note {
        Note { job, label, outcome: Outcome::NeedsAnswer(question) }
    }

    fn body(&self) -> String {
        match &self.outcome {
            Outcome::Done => "Finished.".into(),
            Outcome::PartlyFailed(n) => {
                format!("Finished, but {} could not be completed. Open the Queue to see why.", items(*n as usize))
            }
            Outcome::Failed(Some(why)) => format!("Failed: {why}"),
            Outcome::Failed(None) => "Failed. Open the Queue for details.".into(),
            Outcome::NeedsAnswer(question) => format!("Waiting for your answer: {question}"),
        }
    }
}

fn jobs(n: usize) -> String {
    if n == 1 { "1 job".into() } else { format!("{n} jobs") }
}

/// Collects what happened and decides what is told, and when.
#[derive(Default)]
pub struct Coalescer {
    pending: Vec<Note>,
    /// When the oldest pending note arrived.
    since_ms: Option<i64>,
    /// Jobs already told about: `(job, was it a question)`.
    told: HashSet<(JobId, bool)>,
}

impl Coalescer {
    /// Take a note. False: this job was already told about, so it is dropped.
    /// A job gets at most one "waiting for your answer" and one outcome.
    pub fn push(&mut self, note: Note, now_ms: i64) -> bool {
        let question = matches!(note.outcome, Outcome::NeedsAnswer(_));
        if !self.told.insert((note.job, question)) {
            return false;
        }
        // The outcome of a job replaces its question that was not told yet.
        self.pending.retain(|p| p.job != note.job);
        self.pending.push(note);
        self.since_ms.get_or_insert(now_ms);
        true
    }

    /// When [`Coalescer::flush`] will have something to tell.
    pub fn due_at(&self) -> Option<i64> {
        self.since_ms.map(|t| t + WINDOW_MS)
    }

    /// The notification to show now: `(title, body)`. `None` while still collecting.
    pub fn flush(&mut self, now_ms: i64) -> Option<(String, String)> {
        if self.due_at().is_none_or(|due| now_ms < due) {
            return None;
        }
        self.since_ms = None;
        let notes = std::mem::take(&mut self.pending);
        match notes.as_slice() {
            [] => None,
            [one] => Some((one.label.clone(), one.body())),
            many => {
                let count = |f: fn(&Outcome) -> bool| many.iter().filter(|n| f(&n.outcome)).count();
                let done = count(|o| matches!(o, Outcome::Done));
                let partly = count(|o| matches!(o, Outcome::PartlyFailed(_)));
                let failed = count(|o| matches!(o, Outcome::Failed(_)));
                let asking = count(|o| matches!(o, Outcome::NeedsAnswer(_)));
                let mut parts = vec![];
                if done > 0 {
                    parts.push(format!("{} finished", jobs(done)));
                }
                if partly > 0 {
                    parts.push(format!("{} finished with problems", jobs(partly)));
                }
                if failed > 0 {
                    parts.push(format!("{} failed", jobs(failed)));
                }
                if asking > 0 {
                    parts.push(format!(
                        "{} {} waiting for your answer",
                        jobs(asking),
                        if asking == 1 { "is" } else { "are" }
                    ));
                }
                Some(("Lumiere Sync".into(), format!("{}.", parts.join(", "))))
            }
        }
    }
}

/// Should this be told outside the window at all?
pub fn wanted(notifications_on: bool, window_in_front: bool) -> bool {
    notifications_on && !window_in_front
}

#[cfg(test)]
pub mod testing {
    use super::Notifier;
    use std::sync::{Arc, Mutex};

    /// Remembers what would have been shown.
    #[derive(Default, Clone)]
    pub struct Recorder(pub Arc<Mutex<Vec<(String, String)>>>);

    impl Notifier for Recorder {
        fn show(&self, title: &str, body: &str) {
            self.0.lock().unwrap().push((title.to_string(), body.to_string()));
        }
    }

    impl Recorder {
        pub fn shown(&self) -> Vec<(String, String)> {
            self.0.lock().unwrap().clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(job: JobId, outcome: Outcome) -> Note {
        Note { job, label: format!("Copy {job}"), outcome }
    }

    #[test]
    fn one_job_is_told_by_name_after_the_window() {
        let mut c = Coalescer::default();
        assert_eq!(c.flush(0), None);
        assert!(c.push(note(1, Outcome::Done), 1_000));
        assert_eq!(c.due_at(), Some(3_000));
        assert_eq!(c.flush(2_999), None, "still collecting");
        assert_eq!(c.flush(3_000), Some(("Copy 1".into(), "Finished.".into())));
        assert_eq!(c.flush(9_000), None, "told once");
        assert_eq!(c.due_at(), None);
    }

    #[test]
    fn several_within_two_seconds_become_one_summary() {
        let mut c = Coalescer::default();
        c.push(note(1, Outcome::Done), 0);
        c.push(note(2, Outcome::Done), 500);
        c.push(note(3, Outcome::Failed(None)), 1_900);
        c.push(note(4, Outcome::PartlyFailed(2)), 1_950);
        c.push(note(5, Outcome::NeedsAnswer("“a.mov” already exists".into())), 1_990);
        assert_eq!(c.due_at(), Some(2_000), "counted from the first");
        assert_eq!(
            c.flush(2_000),
            Some((
                "Lumiere Sync".into(),
                "2 jobs finished, 1 job finished with problems, 1 job failed, 1 job is waiting for your answer.".into()
            ))
        );
        // The next one starts a new window.
        c.push(note(6, Outcome::Failed(Some("the disk is full".into()))), 10_000);
        assert_eq!(c.flush(11_000), None);
        assert_eq!(c.flush(12_000), Some(("Copy 6".into(), "Failed: the disk is full".into())));
    }

    #[test]
    fn a_job_is_told_once_per_kind() {
        let mut c = Coalescer::default();
        assert!(c.push(note(1, Outcome::NeedsAnswer("first".into())), 0));
        assert!(!c.push(note(1, Outcome::NeedsAnswer("second".into())), 100), "one question notice per job");
        assert_eq!(c.flush(2_000), Some(("Copy 1".into(), "Waiting for your answer: first".into())));
        assert!(!c.push(note(1, Outcome::NeedsAnswer("third".into())), 5_000));
        assert!(c.push(note(1, Outcome::Done), 6_000), "its outcome is still told");
        assert!(!c.push(note(1, Outcome::Failed(None)), 6_100), "once");
        assert_eq!(c.flush(8_000), Some(("Copy 1".into(), "Finished.".into())));

        // A question and the outcome inside one window: only the outcome is told.
        assert!(c.push(note(2, Outcome::NeedsAnswer("q".into())), 10_000));
        assert!(c.push(note(2, Outcome::PartlyFailed(1)), 10_500));
        let (title, body) = c.flush(12_000).unwrap();
        assert_eq!(title, "Copy 2");
        assert!(body.starts_with("Finished, but 1 item could not be completed"), "{body}");
    }

    #[test]
    fn only_when_switched_on_and_the_window_is_not_in_front() {
        assert!(wanted(true, false));
        assert!(!wanted(true, true));
        assert!(!wanted(false, false));
    }
}
