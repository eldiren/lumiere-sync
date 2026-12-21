//! The update check (SEC-6).
//!
//! One plain web request to the project's release page: no account, no
//! identifiers, nothing about this computer beyond the program's version in
//! the `User-Agent`. It tells the person that a newer version exists.
//!
//! A build that knows the maintainer's public key (`LSYNC_UPDATE_KEY` when it
//! is compiled) can also download the new package, when the person asks. The
//! package is kept only if the release's list of checksums is signed with that
//! key and the package matches it. The person installs it; the app never does.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use sha2::{Digest as _, Sha256};

/// Where the latest release is described.
pub const UPDATE_URL: &str = "https://gitea.lolumi.com/api/v1/repos/eldiren/lumiere-sync/releases/latest";
/// Overrides [`UPDATE_URL`] (tests and local trials).
pub const UPDATE_URL_ENV: &str = "LSYNC_UPDATE_URL";
/// The only place a release page may be opened from.
pub const RELEASE_PAGE_PREFIX: &str = "https://gitea.lolumi.com/";
/// How often the check is repeated while the app stays open.
pub const CHECK_EVERY: Duration = Duration::from_secs(24 * 60 * 60);
const TIMEOUT: Duration = Duration::from_secs(10);

pub fn endpoint() -> String {
    std::env::var(UPDATE_URL_ENV).ok().filter(|u| !u.trim().is_empty()).unwrap_or_else(|| UPDATE_URL.to_string())
}

pub fn user_agent() -> String {
    format!("LumiereSync/{}", env!("CARGO_PKG_VERSION"))
}

/// A release newer than the running program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub version: String,
    /// The release page, only when it is on the project's own site.
    pub page: Option<String>,
    /// Name and address of the files of the release that are on the project's own site.
    pub files: Vec<(String, String)>,
}

/// Whose updates are taken, and from where.
#[derive(Debug, Clone)]
pub struct Trust {
    pub key: Option<ls_update::PublicKey>,
    /// Every address must begin with this.
    pub site: String,
}

/// The public key this program was built with. A key that is not one stops the build.
const BUILT_IN_KEY: Option<ls_update::PublicKey> = match option_env!("LSYNC_UPDATE_KEY") {
    None => None,
    Some(text) if text.is_empty() => None,
    Some(text) => match ls_update::from_hex(text) {
        Some(key) => Some(key),
        None => panic!("LSYNC_UPDATE_KEY must be the 64 digits printed by `ls-release keygen`"),
    },
};

impl Default for Trust {
    fn default() -> Self {
        Trust { key: BUILT_IN_KEY, site: RELEASE_PAGE_PREFIX.into() }
    }
}

impl Trust {
    fn allows(&self, url: &str) -> bool {
        url.starts_with(&self.site) && !url.chars().any(|c| c.is_whitespace() || c.is_control())
    }
}

/// The version a release tag names, if it is newer than `running` (semver
/// order: 1.2.0-beta.1 comes before 1.2.0). Anything that is not a version is no update.
pub fn newer_version(tag: &str, running: &str) -> Option<String> {
    let tag = tag.trim();
    let tag = tag.strip_prefix(['v', 'V']).unwrap_or(tag);
    let offered = semver::Version::parse(tag).ok()?;
    let running = semver::Version::parse(running.trim()).ok()?;
    (offered > running).then(|| offered.to_string())
}

/// Only pages of the project's own site are ever opened.
pub fn page_allowed(url: &str) -> bool {
    Trust::default().allows(url)
}

/// Read the answer of the release API. `None`: nothing newer, or not an answer we understand.
pub fn parse_release(body: &str, running: &str, trust: &Trust) -> Option<Release> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let version = newer_version(value.get("tag_name")?.as_str()?, running)?;
    let page = value.get("html_url").and_then(|u| u.as_str()).filter(|u| page_allowed(u)).map(str::to_string);
    let text = |v: &serde_json::Value, key: &str| v.get(key).and_then(|t| t.as_str()).map(str::to_string);
    let files = value
        .get("assets")
        .and_then(|a| a.as_array())
        .into_iter()
        .flatten()
        .filter_map(|a| Some((text(a, "name")?, text(a, "browser_download_url")?)))
        .filter(|(_, url)| trust.allows(url))
        .collect();
    Some(Release { version, page, files })
}

/// Ask `url` for the latest release. `Ok(None)`: this version is current.
pub async fn check(url: &str, running: &str, trust: &Trust) -> Result<Option<Release>, String> {
    let body = get_small(&client()?, url).await?;
    Ok(parse_release(&body, running, trust))
}

fn client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .user_agent(user_agent())
        .connect_timeout(TIMEOUT)
        .read_timeout(TIMEOUT)
        // The answer comes from the address asked, or not at all.
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| e.to_string())
}

async fn get(client: &reqwest::Client, url: &str) -> Result<reqwest::Response, String> {
    let response = client.get(url).send().await.map_err(|e| e.without_url().to_string())?;
    if !response.status().is_success() {
        return Err(format!("the server answered {}", response.status()));
    }
    Ok(response)
}

/// A text of at most [`SMALL`] bytes, in at most [`TIMEOUT`].
async fn get_small(client: &reqwest::Client, url: &str) -> Result<String, String> {
    let read = async {
        let mut response = get(client, url).await?;
        let mut body = vec![];
        while let Some(chunk) = response.chunk().await.map_err(|e| e.without_url().to_string())? {
            body.extend_from_slice(&chunk);
            if body.len() > SMALL {
                return Err("the answer is too long".to_string());
            }
        }
        String::from_utf8(body).map_err(|_| "the answer is not text".to_string())
    };
    tokio::time::timeout(TIMEOUT, read).await.map_err(|_| "the server took too long".to_string())?
}

const SMALL: usize = 1024 * 1024;
/// No package comes near this; it keeps a wrong server from filling the disk.
const LARGEST_PACKAGE: u64 = 1024 * 1024 * 1024;

/// Kinds of package that fit this installation, the best first: system and extension.
fn package_kinds() -> Vec<(String, &'static str)> {
    let exe = std::env::current_exe().unwrap_or_default();
    if cfg!(windows) {
        // Only a copy put there by the installer has its uninstaller next to it.
        let installed = exe.with_file_name("unins000.exe").exists();
        let kinds = if installed { ["exe", "zip"] } else { ["zip", "exe"] };
        kinds.map(|k| ("windows-x86_64".to_string(), k)).to_vec()
    } else if cfg!(target_os = "macos") {
        ["dmg", "app.zip"].map(|k| ("macos-universal".to_string(), k)).to_vec()
    } else {
        let first = if Path::new("/.flatpak-info").exists() {
            "flatpak"
        } else if std::env::var_os("APPIMAGE").is_some() {
            "AppImage"
        } else if Path::new("/usr/bin/dpkg").exists() {
            "deb"
        } else {
            "rpm"
        };
        let mut kinds = vec![first];
        kinds.extend(["AppImage"].iter().filter(|k| **k != first));
        kinds.into_iter().map(|k| (format!("linux-{}", std::env::consts::ARCH), k)).collect()
    }
}

/// What is needed to fetch a release: the package for this computer, the list and its signature.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offer {
    pub name: String,
    package: String,
    list: String,
    signature: String,
}

/// `None` if this build has no key, or the release lacks a signed list or a package for this computer.
pub fn offer(release: &Release, trust: &Trust) -> Option<Offer> {
    trust.key?;
    let address = |name: &str| release.files.iter().find(|(n, _)| n == name).map(|(_, url)| url.clone());
    let (list, signature) = (address(ls_update::LIST_NAME)?, address(ls_update::SIGNATURE_NAME)?);
    package_kinds().into_iter().find_map(|(system, extension)| {
        let name = ls_update::package_name(&release.version, &system, extension);
        Some(Offer { package: address(&name)?, name, list: list.clone(), signature: signature.clone() })
    })
}

/// Fetch the package into `folder`. The file has its name only once it is complete and checked.
/// `received` counts the bytes as they come.
pub async fn fetch(offer: &Offer, trust: &Trust, folder: &Path, received: &AtomicU64) -> Result<PathBuf, String> {
    use std::io::Write as _;
    let key = trust.key.ok_or("this build cannot check updates")?;
    let client = client()?;
    let list = get_small(&client, &offer.list).await?;
    let signature = get_small(&client, &offer.signature).await?;
    if !ls_update::is_signed(&key, list.as_bytes(), &signature) {
        return Err("the release is not signed by the makers of this app".into());
    }
    let want = ls_update::checksum_of(&list, &offer.name)
        .ok_or_else(|| format!("the signed list of the release does not contain {}", offer.name))?;

    let target = folder.join(&offer.name);
    if target.symlink_metadata().is_ok() {
        return match ls_update::checksum_of_file(&target) {
            Ok(sum) if sum == want => Ok(target),
            _ => Err(format!("{} already exists and is a different file", target.display())),
        };
    }
    std::fs::create_dir_all(folder).map_err(|e| format!("{}: {e}", folder.display()))?;
    let part = Part(folder.join(format!("{}.{}.lspart", offer.name, std::process::id())));
    let say = |e: std::io::Error| format!("{}: {e}", part.0.display());
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&part.0).map_err(say)?;
    let mut response = get(&client, &offer.package).await?;
    let (mut hasher, mut size) = (Sha256::new(), 0);
    while let Some(chunk) = response.chunk().await.map_err(|e| e.without_url().to_string())? {
        size += chunk.len() as u64;
        if size > LARGEST_PACKAGE {
            return Err("the package is too large to be one of ours".into());
        }
        file.write_all(&chunk).map_err(say)?;
        hasher.update(&chunk);
        received.store(size, Ordering::Relaxed);
    }
    if <[u8; 32]>::from(hasher.finalize()) != want {
        return Err("the package does not match the signed list. It was deleted".into());
    }
    file.sync_all().map_err(say)?;
    drop(file);
    std::fs::rename(&part.0, &target).map_err(say)?;
    // SEC-5. Without support for the marker the file is still good.
    let _ = ls_engine::origin::mark_downloaded(&target, &offer.package);
    Ok(target)
}

/// An unfinished file, deleted when it goes out of use.
struct Part(PathBuf);

impl Drop for Part {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_compared_in_semver_order() {
        assert_eq!(newer_version("v1.2.0", "1.1.9"), Some("1.2.0".into()));
        assert_eq!(newer_version("1.10.0", "1.9.0"), Some("1.10.0".into()), "numbers, not text");
        assert_eq!(newer_version(" V2.0.0 ", "1.9.0"), Some("2.0.0".into()));
        assert_eq!(newer_version("v1.2.0", "1.2.0"), None, "the same version");
        assert_eq!(newer_version("v1.1.0", "1.2.0"), None, "older");
        // Pre-releases come before their release.
        assert_eq!(newer_version("v1.2.0-beta.1", "1.2.0"), None);
        assert_eq!(newer_version("v1.2.0", "1.2.0-beta.1"), Some("1.2.0".into()));
        assert_eq!(newer_version("v1.3.0-rc.1", "1.2.0"), Some("1.3.0-rc.1".into()));
        assert_eq!(newer_version("v1.2.0-beta.2", "1.2.0-beta.10"), None);
        // Build metadata and garbage.
        assert_eq!(newer_version("v1.2.0+build.5", "1.1.0"), Some("1.2.0+build.5".into()));
        for garbage in ["", "v", "latest", "1.2", "v1.2.x", "1.2.3.4", "../../etc", "v-1.0.0", "１.２.３"] {
            assert_eq!(newer_version(garbage, "0.1.0"), None, "{garbage:?}");
        }
        assert_eq!(newer_version("v9.9.9", "not a version"), None);
    }

    #[test]
    fn only_the_projects_own_pages_are_opened() {
        assert!(page_allowed("https://gitea.lolumi.com/eldiren/lumiere-sync/releases/tag/v1.2.0"));
        for bad in [
            "http://gitea.lolumi.com/eldiren/lumiere-sync/releases",
            "https://gitea.lolumi.com.evil.example/releases",
            "https://gitea.lolumi.com",
            "https://evil.example/https://gitea.lolumi.com/",
            " https://gitea.lolumi.com/x",
            "https://gitea.lolumi.com/x y",
            "https://gitea.lolumi.com/x\n",
            "file:///C:/Windows/System32/calc.exe",
            "javascript:alert(1)",
            "",
        ] {
            assert!(!page_allowed(bad), "{bad:?}");
        }
    }

    #[test]
    fn the_answer_is_read_carefully() {
        let page = "https://gitea.lolumi.com/eldiren/lumiere-sync/releases/tag/v9.0.0";
        let body = format!(r#"{{"tag_name":"v9.0.0","html_url":"{page}","name":"Nine"}}"#);
        assert_eq!(
            parse_release(&body, "0.1.0", &Trust::default()),
            Some(Release { version: "9.0.0".into(), page: Some(page.into()), files: vec![] })
        );
        // A page elsewhere is not kept; the notice still shows.
        let elsewhere = r#"{"tag_name":"v9.0.0","html_url":"https://evil.example/download"}"#;
        assert_eq!(
            parse_release(elsewhere, "0.1.0", &Trust::default()),
            Some(Release { version: "9.0.0".into(), page: None, files: vec![] })
        );
        assert_eq!(parse_release(r#"{"tag_name":"v9.0.0"}"#, "9.0.0", &Trust::default()), None);
        for garbage in ["", "<html>busy</html>", "[]", "{}", r#"{"tag_name":7}"#, r#"{"tag_name":"soon"}"#] {
            assert_eq!(parse_release(garbage, "0.1.0", &Trust::default()), None, "{garbage:?}");
        }
    }

    #[test]
    fn the_address_can_be_overridden_only_by_its_own_variable() {
        assert!(UPDATE_URL.starts_with(RELEASE_PAGE_PREFIX));
        assert_eq!(user_agent(), format!("LumiereSync/{}", env!("CARGO_PKG_VERSION")));
    }

    /// A local stand-in for the release server that remembers what it was sent.
    async fn serve(body: &'static str, status: u16) -> (String, std::sync::Arc<std::sync::Mutex<Vec<Vec<String>>>>) {
        use axum::http::{HeaderMap, StatusCode};
        let seen = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
        let record = seen.clone();
        let app = axum::Router::new().route(
            "/latest",
            axum::routing::get(move |headers: HeaderMap| {
                let record = record.clone();
                async move {
                    let mut names: Vec<String> =
                        headers.iter().map(|(k, v)| format!("{k}: {}", v.to_str().unwrap_or("?"))).collect();
                    names.sort();
                    record.lock().unwrap().push(names);
                    (StatusCode::from_u16(status).unwrap(), body)
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/latest", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (url, seen)
    }

    #[tokio::test]
    async fn the_request_carries_the_version_and_nothing_about_the_person() {
        let (url, seen) =
            serve(r#"{"tag_name":"v99.0.0","html_url":"https://gitea.lolumi.com/eldiren/lumiere-sync/releases"}"#, 200)
                .await;
        let found = check(&url, "0.1.0", &Trust::default()).await.unwrap();
        assert_eq!(
            found,
            Some(Release {
                version: "99.0.0".into(),
                page: Some("https://gitea.lolumi.com/eldiren/lumiere-sync/releases".into()),
                files: vec![]
            })
        );
        assert_eq!(check(&url, "99.0.0", &Trust::default()).await, Ok(None), "current: nothing to tell");
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 2);
        let host = url.trim_start_matches("http://").trim_end_matches("/latest");
        assert_eq!(
            seen[0],
            ["accept: */*".to_string(), format!("host: {host}"), format!("user-agent: {}", user_agent())],
            "only what a plain web request needs"
        );
    }

    #[tokio::test]
    async fn failures_are_errors_not_updates() {
        let (url, _) = serve("busy", 503).await;
        assert!(check(&url, "0.1.0", &Trust::default()).await.unwrap_err().contains("503"));
        let (url, _) = serve("<html>not json</html>", 200).await;
        assert_eq!(check(&url, "0.1.0", &Trust::default()).await, Ok(None));
        // Nothing listens here.
        assert!(check("http://127.0.0.1:9/latest", "0.1.0", &Trust::default()).await.is_err());
    }
}
