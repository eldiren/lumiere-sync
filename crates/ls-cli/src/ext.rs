//! Browser integration shared by `lsync extension …` and the native-messaging host
//! (spec UI-13, PKG-12; protocol in `extension/PROTOCOL.md`).
#![allow(dead_code)]

use serde::Deserialize;
use std::path::{Path, PathBuf};

pub const HOST_NAME: &str = "com.lumiere_sync.host";
const HOST_DESCRIPTION: &str = "Lumiere Sync download hand-off";

/// The only extensions allowed to talk to the host.
#[derive(Debug, Deserialize)]
pub struct Ids {
    #[serde(default)]
    pub chrome: Vec<String>,
    #[serde(default)]
    pub edge: Vec<String>,
    #[serde(default)]
    pub firefox: Vec<String>,
}

pub fn ids() -> Ids {
    serde_json::from_str(include_str!("../../../extension/ids.json")).expect("extension/ids.json is valid")
}

impl Ids {
    pub fn chromium_origins(&self) -> Vec<String> {
        let mut v: Vec<String> =
            self.chrome.iter().chain(&self.edge).map(|id| format!("chrome-extension://{id}/")).collect();
        v.sort();
        v.dedup();
        v
    }

    /// Whether the browser started the host for one of our extensions. Chrome
    /// and Edge pass the caller's origin; Firefox passes the manifest path and the add-on ID.
    pub fn caller_allowed(&self, args: &[String]) -> bool {
        let origins = self.chromium_origins();
        args.iter().any(|a| origins.iter().any(|o| o == a) || self.firefox.iter().any(|f| f == a))
    }
}

fn exe_name(base: &str) -> String {
    if cfg!(windows) { format!("{base}.exe") } else { base.to_string() }
}

/// A program installed beside this one.
pub fn sibling(base: &str) -> Option<PathBuf> {
    let me = std::env::current_exe().ok()?;
    let p = me.parent()?.join(exe_name(base));
    p.is_file().then_some(p)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flavor {
    Chromium,
    Firefox,
}

pub struct Target {
    pub browser: &'static str,
    pub flavor: Flavor,
    /// Where the manifest file goes.
    pub manifest: PathBuf,
    /// Windows: the registry key (under HKCU) whose default value points at the manifest.
    pub registry_key: Option<String>,
    /// The browser's own folder; when it is missing the browser is not installed.
    pub marker: Option<PathBuf>,
}

fn home() -> Option<PathBuf> {
    std::env::home_dir()
}

/// Every place a supported browser looks for the host, for the current user.
pub fn targets(config_dir: &Path) -> Vec<Target> {
    let mut out = vec![];
    let file = format!("{HOST_NAME}.json");
    if cfg!(windows) {
        let dir = config_dir.join("native-messaging");
        for (browser, flavor, key, sub) in [
            ("Chrome", Flavor::Chromium, r"Software\Google\Chrome\NativeMessagingHosts", "chromium"),
            ("Edge", Flavor::Chromium, r"Software\Microsoft\Edge\NativeMessagingHosts", "chromium"),
            ("Chromium", Flavor::Chromium, r"Software\Chromium\NativeMessagingHosts", "chromium"),
            ("Firefox", Flavor::Firefox, r"Software\Mozilla\NativeMessagingHosts", "firefox"),
        ] {
            out.push(Target {
                browser,
                flavor,
                manifest: dir.join(sub).join(&file),
                registry_key: Some(format!(r"{key}\{HOST_NAME}")),
                marker: None,
            });
        }
    } else if let Some(h) = home() {
        let list: Vec<(&'static str, Flavor, PathBuf)> = if cfg!(target_os = "macos") {
            let s = h.join("Library/Application Support");
            vec![
                ("Chrome", Flavor::Chromium, s.join("Google/Chrome")),
                ("Edge", Flavor::Chromium, s.join("Microsoft Edge")),
                ("Chromium", Flavor::Chromium, s.join("Chromium")),
                ("Firefox", Flavor::Firefox, s.join("Mozilla")),
            ]
        } else {
            let c = std::env::var_os("XDG_CONFIG_HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or(h.join(".config"));
            vec![
                ("Chrome", Flavor::Chromium, c.join("google-chrome")),
                ("Edge", Flavor::Chromium, c.join("microsoft-edge")),
                ("Chromium", Flavor::Chromium, c.join("chromium")),
                ("Firefox", Flavor::Firefox, h.join(".mozilla")),
            ]
        };
        for (browser, flavor, root) in list {
            let sub = if flavor == Flavor::Firefox && !cfg!(target_os = "macos") {
                "native-messaging-hosts"
            } else {
                "NativeMessagingHosts"
            };
            out.push(Target {
                browser,
                flavor,
                manifest: root.join(sub).join(&file),
                registry_key: None,
                marker: Some(root),
            });
        }
    }
    out
}

pub fn manifest_json(flavor: Flavor, host: &Path, ids: &Ids) -> String {
    let mut m = serde_json::json!({
        "name": HOST_NAME,
        "description": HOST_DESCRIPTION,
        "path": host.to_string_lossy(),
        "type": "stdio",
    });
    match flavor {
        Flavor::Chromium => m["allowed_origins"] = serde_json::json!(ids.chromium_origins()),
        Flavor::Firefox => m["allowed_extensions"] = serde_json::json!(ids.firefox),
    }
    serde_json::to_string_pretty(&m).unwrap_or_default()
}

#[cfg(windows)]
mod reg {
    use winreg::RegKey;
    use winreg::enums::HKEY_CURRENT_USER;

    pub fn set(key: &str, value: &str) -> std::io::Result<()> {
        let (k, _) = RegKey::predef(HKEY_CURRENT_USER).create_subkey(key)?;
        k.set_value("", &value)
    }
    pub fn get(key: &str) -> Option<String> {
        RegKey::predef(HKEY_CURRENT_USER).open_subkey(key).ok()?.get_value("").ok()
    }
    pub fn delete(key: &str) -> std::io::Result<()> {
        match RegKey::predef(HKEY_CURRENT_USER).delete_subkey(key) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            r => r,
        }
    }
}

#[cfg(not(windows))]
mod reg {
    pub fn set(_: &str, _: &str) -> std::io::Result<()> {
        Ok(())
    }
    pub fn get(_: &str) -> Option<String> {
        None
    }
    pub fn delete(_: &str) -> std::io::Result<()> {
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum State {
    Registered,
    /// Registered, but for a host program at another path (an older install).
    Stale,
    NotRegistered,
    BrowserNotFound,
}

pub fn state(t: &Target, host: Option<&Path>) -> State {
    if let Some(key) = &t.registry_key {
        match reg::get(key) {
            Some(p) if Path::new(&p) == t.manifest => {}
            Some(_) => return State::Stale,
            None => return State::NotRegistered,
        }
    }
    let Ok(text) = std::fs::read_to_string(&t.manifest) else {
        return match &t.marker {
            Some(m) if !m.is_dir() => State::BrowserNotFound,
            _ => State::NotRegistered,
        };
    };
    let path =
        serde_json::from_str::<serde_json::Value>(&text).ok().and_then(|v| v["path"].as_str().map(PathBuf::from));
    match (path, host) {
        (Some(p), Some(h)) if p == h => State::Registered,
        (Some(p), None) if p.is_file() => State::Registered,
        _ => State::Stale,
    }
}

/// Register for one browser. `Ok(false)`: that browser is not installed, nothing was written.
pub fn register(t: &Target, host: &Path, ids: &Ids) -> std::io::Result<bool> {
    if t.marker.as_ref().is_some_and(|m| !m.is_dir()) {
        return Ok(false);
    }
    if let Some(dir) = t.manifest.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&t.manifest, manifest_json(t.flavor, host, ids))?;
    if let Some(key) = &t.registry_key {
        reg::set(key, &t.manifest.to_string_lossy())?;
    }
    Ok(true)
}

/// Remove our registration; other programs' hosts are never touched.
pub fn unregister(t: &Target) -> std::io::Result<()> {
    if let Some(key) = &t.registry_key {
        reg::delete(key)?;
    }
    match std::fs::remove_file(&t.manifest) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_listed_extensions_are_accepted() {
        let ids = ids();
        let id = &ids.chrome[0];
        assert!(ids.caller_allowed(&[format!("chrome-extension://{id}/"), "--parent-window=0".into()]));
        assert!(ids.caller_allowed(&["/path/manifest.json".into(), ids.firefox[0].clone()]));
        assert!(!ids.caller_allowed(&["chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/".into()]));
        assert!(!ids.caller_allowed(std::slice::from_ref(id)));
        assert!(!ids.caller_allowed(&[]));
    }

    #[test]
    fn manifests_name_the_right_callers() {
        let ids = ids();
        let c: serde_json::Value =
            serde_json::from_str(&manifest_json(Flavor::Chromium, Path::new("/x/host"), &ids)).unwrap();
        assert_eq!(c["name"], HOST_NAME);
        assert_eq!(c["type"], "stdio");
        assert!(c["allowed_origins"][0].as_str().unwrap().starts_with("chrome-extension://"));
        assert!(c.get("allowed_extensions").is_none());
        let f: serde_json::Value =
            serde_json::from_str(&manifest_json(Flavor::Firefox, Path::new("/x/host"), &ids)).unwrap();
        assert_eq!(f["allowed_extensions"][0], ids.firefox[0].as_str());
        assert!(f.get("allowed_origins").is_none());
    }
}
