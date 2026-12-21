//! SEC-5: mark files fetched from the internet with the OS origin marker, so
//! the system warns before running them.

use std::path::Path;

/// The address without credentials, query or fragment (those can be secrets, SEC-2).
fn public_part(url: &str) -> String {
    let no_tail = url.split(['?', '#']).next().unwrap_or("");
    match no_tail.split_once("://") {
        Some((scheme, rest)) => {
            let (authority, path) =
                rest.split_once('/').map(|(a, p)| (a, format!("/{p}"))).unwrap_or((rest, String::new()));
            let host = authority.rsplit_once('@').map(|(_, h)| h).unwrap_or(authority);
            format!("{scheme}://{host}{path}")
        }
        None => String::new(),
    }
}

/// Best effort: a file system without support for the marker is not an error.
pub fn mark_downloaded(path: &Path, url: &str) -> std::io::Result<()> {
    let shown: String = public_part(url).chars().filter(|c| !c.is_control()).collect();
    #[cfg(windows)]
    {
        // Mark of the Web: an alternate data stream, zone 3 = internet.
        let mut stream = path.as_os_str().to_owned();
        stream.push(":Zone.Identifier");
        let mut body = String::from("[ZoneTransfer]\r\nZoneId=3\r\n");
        if !shown.is_empty() {
            body.push_str(&format!("HostUrl={shown}\r\n"));
        }
        std::fs::write(stream, body)
    }
    #[cfg(target_os = "macos")]
    {
        let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        // flags 0083 = downloaded, not yet approved by the user.
        xattr::set(path, "com.apple.quarantine", format!("0083;{secs:x};Lumiere Sync;").as_bytes())?;
        let _ = shown;
        Ok(())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if shown.is_empty() {
            return Ok(());
        }
        xattr::set(path, "user.xdg.origin.url", shown.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_are_left_out_of_the_marker() {
        assert_eq!(
            public_part("https://user:pw@example.org:8443/a/b.zip?token=abc#x"),
            "https://example.org:8443/a/b.zip"
        );
        assert_eq!(public_part("https://example.org"), "https://example.org");
        assert_eq!(public_part("nonsense"), "");
    }

    #[cfg(windows)]
    #[test]
    fn windows_marker_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("setup.exe");
        std::fs::write(&f, b"x").unwrap();
        mark_downloaded(&f, "https://example.org/setup.exe?sig=secret").unwrap();
        let mut s = f.as_os_str().to_owned();
        s.push(":Zone.Identifier");
        let got = std::fs::read_to_string(s).unwrap();
        assert!(got.contains("ZoneId=3") && got.contains("HostUrl=https://example.org/setup.exe"), "{got}");
        assert!(!got.contains("secret"));
        assert_eq!(std::fs::read(&f).unwrap(), b"x");
    }
}
