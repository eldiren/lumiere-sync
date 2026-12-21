//! Keeping the computer awake while transfers run (UI-18).

use std::sync::mpsc::{Sender, channel};

/// Something that can hold the system awake.
pub trait Awake {
    fn set(&self, on: bool);
}

/// Should the system be kept awake right now?
pub fn wanted(setting_on: bool, running_jobs: usize) -> bool {
    setting_on && running_jobs > 0
}

/// Asks the operating system not to go to sleep from idleness. The screen may
/// still turn off, and closing the lid or choosing Sleep still works.
///
/// The request belongs to the thread that made it (on Windows), so one thread
/// makes it and takes it back.
pub struct SystemAwake {
    tx: Sender<bool>,
}

impl SystemAwake {
    pub fn start() -> Self {
        let (tx, rx) = channel::<bool>();
        let spawned = std::thread::Builder::new().name("lumiere-awake".into()).spawn(move || {
            let mut held: Option<keepawake::KeepAwake> = None;
            // Ends when the sender is dropped; dropping `held` releases the request.
            while let Ok(on) = rx.recv() {
                if on && held.is_none() {
                    let request = keepawake::Builder::default()
                        .idle(true)
                        .reason("Transfers are running")
                        .app_name("Lumiere Sync")
                        .app_reverse_domain("app.lumiere_sync.LumiereSync")
                        .create();
                    match request {
                        Ok(k) => {
                            crate::debug_log!("the system is asked to stay awake");
                            held = Some(k);
                        }
                        Err(e) => crate::debug_log!("the system could not be asked to stay awake: {e}"),
                    }
                } else if !on && held.take().is_some() {
                    crate::debug_log!("the system may sleep again");
                }
            }
        });
        if let Err(e) = spawned {
            crate::debug_log!("no thread for keeping the system awake: {e}");
        }
        Self { tx }
    }
}

impl Awake for SystemAwake {
    fn set(&self, on: bool) {
        let _ = self.tx.send(on);
    }
}

#[cfg(test)]
pub mod testing {
    use super::Awake;
    use std::cell::RefCell;
    use std::rc::Rc;

    /// Remembers every change asked for.
    #[derive(Default, Clone)]
    pub struct Recorder(pub Rc<RefCell<Vec<bool>>>);

    impl Awake for Recorder {
        fn set(&self, on: bool) {
            self.0.borrow_mut().push(on);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn awake_only_while_something_runs_and_the_setting_is_on() {
        assert!(wanted(true, 1));
        assert!(wanted(true, 5));
        assert!(!wanted(true, 0));
        assert!(!wanted(false, 3));
    }
}
