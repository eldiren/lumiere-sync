//! Connecting the browser extension from Settings (PKG-12).
//!
//! The work is done by `lsync extension …`, the program installed beside this
//! one; this module only runs it and reads what it prints.

use std::path::PathBuf;

/// What a finished program left behind.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Output {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Runs `lsync` with the given arguments.
pub trait Runner: Send + Sync {
    fn run(&self, args: &[&str]) -> Result<Output, String>;
}

pub const STATUS: [&str; 3] = ["--json", "extension", "status"];
pub const REGISTER: [&str; 2] = ["extension", "register"];
pub const UNREGISTER: [&str; 2] = ["extension", "unregister"];

fn exe_name(base: &str) -> String {
    if cfg!(windows) { format!("{base}.exe") } else { base.to_string() }
}

/// `lsync`, installed beside this program.
pub fn lsync_beside(app: Option<PathBuf>) -> Result<PathBuf, String> {
    let missing = || {
        "The lsync program was not found beside Lumiere Sync, so the browser extension cannot be set up from here. Reinstall Lumiere Sync, or unpack the whole download into one folder.".to_string()
    };
    let path = app.as_deref().and_then(|a| a.parent()).map(|dir| dir.join(exe_name("lsync"))).ok_or_else(missing)?;
    if path.is_file() { Ok(path) } else { Err(missing()) }
}

/// The command for one request. It gets no console window and no input.
pub fn command(lsync: &std::path::Path, args: &[&str]) -> std::process::Command {
    let mut command = std::process::Command::new(lsync);
    command
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        // CREATE_NO_WINDOW: a console program started from a window would flash a black box.
        command.creation_flags(0x0800_0000);
    }
    command
}

/// Runs nothing: the page has not been connected to the real program (tests).
pub struct Unavailable;

impl Runner for Unavailable {
    fn run(&self, _: &[&str]) -> Result<Output, String> {
        Err("The browser extension cannot be set up from this window yet.".to_string())
    }
}

/// Runs the real `lsync` found beside this program.
pub struct LsyncRunner;

impl Runner for LsyncRunner {
    fn run(&self, args: &[&str]) -> Result<Output, String> {
        let lsync = lsync_beside(std::env::current_exe().ok())?;
        let out = command(&lsync, args).output().map_err(|e| format!("lsync could not be started: {e}"))?;
        Ok(Output {
            success: out.status.success(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Link {
    Connected,
    /// Connected to a copy of Lumiere Sync in another folder.
    OtherInstallation,
    NotConnected,
    BrowserNotInstalled,
}

impl Link {
    pub fn text(self) -> &'static str {
        match self {
            Link::Connected => "Connected",
            Link::OtherInstallation => "Connected to another copy of Lumiere Sync. Press Connect to use this one.",
            Link::NotConnected => "Not connected",
            Link::BrowserNotInstalled => "This browser is not installed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserLink {
    pub browser: String,
    pub link: Link,
}

/// Read the lines of `lsync --json extension status`. Lines that are not
/// understood are left out.
pub fn parse_status(stdout: &str) -> Vec<BrowserLink> {
    stdout
        .lines()
        .filter_map(|line| {
            let value: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
            let browser = value.get("browser")?.as_str()?.to_string();
            let state = value.get("state")?.as_str()?;
            let link = if state == "registered" {
                Link::Connected
            } else if state.starts_with("registered for another installation") {
                Link::OtherInstallation
            } else if state == "not registered" {
                Link::NotConnected
            } else if state == "not installed" {
                Link::BrowserNotInstalled
            } else {
                return None;
            };
            Some(BrowserLink { browser, link })
        })
        .collect()
}

/// The per-browser state, or why it cannot be read.
pub fn status(runner: &dyn Runner) -> Result<Vec<BrowserLink>, String> {
    let out = runner.run(&STATUS)?;
    let links = parse_status(&out.stdout);
    if !out.success || links.is_empty() {
        let said = out.stderr.trim();
        return Err(if said.is_empty() {
            "lsync did not say which browsers are connected.".to_string()
        } else {
            format!("lsync could not check the browsers: {said}")
        });
    }
    Ok(links)
}

/// Connect or disconnect every installed browser. Returns what to tell the person.
pub fn change(runner: &dyn Runner, connect: bool) -> Result<String, String> {
    let out = runner.run(if connect { &REGISTER } else { &UNREGISTER })?;
    if out.success {
        return Ok(if connect {
            "Connected. Restart the browser if the extension does not notice at once.".to_string()
        } else {
            "Disconnected. The browser extension can no longer reach Lumiere Sync.".to_string()
        });
    }
    let said = out.stderr.trim();
    let what = if connect { "connected" } else { "disconnected" };
    Err(if said.is_empty() {
        format!("The browsers could not be {what}.")
    } else {
        format!("The browsers could not all be {what}: {said}")
    })
}

#[cfg(test)]
pub mod testing {
    use super::{Output, Runner};
    use std::sync::{Arc, Mutex};

    /// Answers from a script and remembers what it was asked to run.
    #[derive(Clone, Default)]
    pub struct FakeRunner {
        pub calls: Arc<Mutex<Vec<Vec<String>>>>,
        pub status_stdout: Arc<Mutex<String>>,
        pub fail_with: Arc<Mutex<Option<String>>>,
    }

    impl Runner for FakeRunner {
        fn run(&self, args: &[&str]) -> Result<Output, String> {
            self.calls.lock().unwrap().push(args.iter().map(|a| a.to_string()).collect());
            if let Some(stderr) = self.fail_with.lock().unwrap().clone() {
                return Ok(Output { success: false, stdout: String::new(), stderr });
            }
            let stdout =
                if args.contains(&"status") { self.status_stdout.lock().unwrap().clone() } else { String::new() };
            Ok(Output { success: true, stdout, stderr: String::new() })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::FakeRunner;
    use super::*;

    const STATUS_OUT: &str = r#"{"browser":"Chrome","manifest":"C:\\x\\chrome.json","state":"registered"}
{"browser":"Edge","manifest":"C:\\x\\edge.json","state":"not registered"}
{"browser":"Chromium","manifest":"C:\\x\\chromium.json","state":"not installed"}
{"browser":"Firefox","manifest":"C:\\x\\ff.json","state":"registered for another installation (run: lsync extension register)"}
"#;

    #[test]
    fn status_lines_are_read() {
        let links = parse_status(STATUS_OUT);
        let seen: Vec<(&str, Link)> = links.iter().map(|l| (l.browser.as_str(), l.link)).collect();
        assert_eq!(
            seen,
            [
                ("Chrome", Link::Connected),
                ("Edge", Link::NotConnected),
                ("Chromium", Link::BrowserNotInstalled),
                ("Firefox", Link::OtherInstallation)
            ]
        );
        // What is not understood is left out rather than guessed.
        let odd = "warning: something\n{\"browser\":\"Chrome\"}\n{\"browser\":\"Edge\",\"state\":\"half\"}\n\n{\"browser\":7,\"state\":\"registered\"}\n{\"browser\":\"Brave\",\"state\":\"registered\"}";
        assert_eq!(parse_status(odd), [BrowserLink { browser: "Brave".into(), link: Link::Connected }]);
        assert_eq!(parse_status(""), []);
    }

    #[test]
    fn the_right_commands_are_run() {
        let fake = FakeRunner::default();
        *fake.status_stdout.lock().unwrap() = STATUS_OUT.to_string();
        assert_eq!(status(&fake).unwrap().len(), 4);
        assert!(change(&fake, true).unwrap().starts_with("Connected."));
        assert!(change(&fake, false).unwrap().starts_with("Disconnected."));
        assert_eq!(
            *fake.calls.lock().unwrap(),
            [vec!["--json", "extension", "status"], vec!["extension", "register"], vec!["extension", "unregister"]]
        );
    }

    #[test]
    fn failures_are_said_plainly() {
        let fake = FakeRunner::default();
        // Nothing printed: no browsers known.
        assert_eq!(status(&fake).unwrap_err(), "lsync did not say which browsers are connected.");
        *fake.fail_with.lock().unwrap() = Some("Firefox   could not be registered: access denied\n".into());
        assert_eq!(
            change(&fake, true).unwrap_err(),
            "The browsers could not all be connected: Firefox   could not be registered: access denied"
        );
        assert!(status(&fake).unwrap_err().starts_with("lsync could not check the browsers: "));
    }

    #[test]
    fn lsync_is_looked_for_beside_the_app_only() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join(exe_name("lumiere-sync"));
        assert!(lsync_beside(Some(app.clone())).unwrap_err().contains("was not found beside Lumiere Sync"));
        assert!(lsync_beside(None).is_err());
        let lsync = dir.path().join(exe_name("lsync"));
        std::fs::write(&lsync, b"").unwrap();
        assert_eq!(lsync_beside(Some(app)), Ok(lsync.clone()));

        let built = command(&lsync, &STATUS);
        assert_eq!(built.get_program(), lsync.as_os_str());
        assert_eq!(built.get_args().collect::<Vec<_>>(), ["--json", "extension", "status"]);
    }
}
