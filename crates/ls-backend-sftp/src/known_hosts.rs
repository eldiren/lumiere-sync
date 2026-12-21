//! `known_hosts` lookup and update (BE-2).
//!
//! Supports plain, `[host]:port`, wildcard (`*`, `?`), negated (`!`) and
//! hashed (`|1|salt|hash`) host patterns and the `@revoked` marker.
//! `@cert-authority` lines are ignored: host certificates are not requested.

use data_encoding::BASE64;
use hmac::{Hmac, KeyInit, Mac};
use russh::keys::ssh_key::{Algorithm, HashAlg, PublicKey};
use sha1::Sha1;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HostKeyStatus {
    Known,
    Unknown,
    /// The host is recorded with a different key.
    Changed {
        file: PathBuf,
        line: usize,
        recorded_type: String,
    },
    Revoked {
        file: PathBuf,
        line: usize,
    },
}

struct Line {
    file: PathBuf,
    number: usize,
    revoked: bool,
    key: PublicKey,
}

/// The name a host is recorded under: `host`, or `[host]:port` off port 22.
pub(crate) fn host_label(host: &str, port: u16) -> String {
    if port == 22 { host.to_string() } else { format!("[{host}]:{port}") }
}

pub(crate) fn default_path() -> Option<PathBuf> {
    std::env::home_dir().map(|h| h.join(".ssh").join("known_hosts"))
}

/// Files consulted for `user_file`: the user's file plus the system-wide one.
pub(crate) fn lookup_files(user_file: Option<&Path>) -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Some(p) = user_file {
        v.push(p.to_path_buf());
    }
    if cfg!(unix) {
        v.push(PathBuf::from("/etc/ssh/ssh_known_hosts"));
    }
    v
}

fn wildcard_match(pattern: &[u8], text: &[u8]) -> bool {
    match pattern.split_first() {
        None => text.is_empty(),
        Some((b'*', rest)) => (0..=text.len()).any(|i| wildcard_match(rest, &text[i..])),
        Some((b'?', rest)) => !text.is_empty() && wildcard_match(rest, &text[1..]),
        Some((c, rest)) => text.first() == Some(c) && wildcard_match(rest, &text[1..]),
    }
}

/// Does the comma-separated pattern list of a known_hosts line cover `label`?
fn hosts_match(patterns: &str, label: &str) -> bool {
    let mut hit = false;
    for pat in patterns.split(',').filter(|p| !p.is_empty()) {
        if let Some(rest) = pat.strip_prefix("|1|") {
            let mut parts = rest.split('|');
            let (Some(salt), Some(hash)) = (parts.next(), parts.next()) else { continue };
            let (Ok(salt), Ok(hash)) = (BASE64.decode(salt.as_bytes()), BASE64.decode(hash.as_bytes())) else {
                continue;
            };
            if let Ok(mac) = Hmac::<Sha1>::new_from_slice(&salt)
                && mac.chain_update(label.as_bytes()).verify_slice(&hash).is_ok()
            {
                hit = true;
            }
        } else if let Some(neg) = pat.strip_prefix('!') {
            if wildcard_match(neg.as_bytes(), label.as_bytes()) {
                return false;
            }
        } else if wildcard_match(pat.as_bytes(), label.as_bytes()) {
            hit = true;
        }
    }
    hit
}

fn matching_lines(files: &[PathBuf], host: &str, port: u16) -> Vec<Line> {
    let label = host_label(host, port);
    let mut out = Vec::new();
    for file in files {
        let Ok(text) = std::fs::read_to_string(file) else { continue };
        for (i, raw) in text.lines().enumerate() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut fields = line.split_whitespace();
            let mut first = fields.next().unwrap_or("");
            let mut revoked = false;
            if first.starts_with('@') {
                match first {
                    "@revoked" => revoked = true,
                    _ => continue,
                }
                first = fields.next().unwrap_or("");
            }
            let (Some(_key_type), Some(b64)) = (fields.next(), fields.next()) else { continue };
            // A revoked key applies whatever name it was listed under.
            if !revoked && !hosts_match(first, &label) {
                continue;
            }
            let Ok(key) = russh::keys::parse_public_key_base64(b64) else { continue };
            out.push(Line { file: file.clone(), number: i + 1, revoked, key });
        }
    }
    out
}

fn same_family(a: &Algorithm, b: &Algorithm) -> bool {
    matches!((a, b), (Algorithm::Rsa { .. }, Algorithm::Rsa { .. })) || a == b
}

/// Key algorithms this host is recorded with, so the handshake can ask the
/// server for a key we are able to compare (as OpenSSH does).
pub(crate) fn known_algorithms(files: &[PathBuf], host: &str, port: u16) -> Vec<Algorithm> {
    matching_lines(files, host, port).into_iter().filter(|l| !l.revoked).map(|l| l.key.algorithm()).collect()
}

/// Put the algorithms the host is known by first.
pub(crate) fn prefer_known(default: &[Algorithm], known: &[Algorithm]) -> Vec<Algorithm> {
    let (mut first, rest): (Vec<Algorithm>, Vec<Algorithm>) =
        default.iter().cloned().partition(|a| known.iter().any(|k| same_family(a, k)));
    first.extend(rest);
    first
}

pub(crate) fn check(files: &[PathBuf], host: &str, port: u16, key: &PublicKey) -> HostKeyStatus {
    let lines = matching_lines(files, host, port);
    if let Some(l) = lines.iter().find(|l| l.revoked && l.key.key_data() == key.key_data()) {
        return HostKeyStatus::Revoked { file: l.file.clone(), line: l.number };
    }
    let recorded: Vec<&Line> = lines.iter().filter(|l| !l.revoked).collect();
    if recorded.iter().any(|l| l.key.key_data() == key.key_data()) {
        return HostKeyStatus::Known;
    }
    // The host is recorded, but not with this key. A different key of the same
    // type is the classic changed key. A key of another type is treated the
    // same way: we asked for the recorded type first, so a server that still
    // owned that key would have used it. Treating it as merely "unknown" would
    // let an impostor turn a hard failure into a trust prompt.
    let algo = key.algorithm();
    let same = recorded.iter().find(|l| same_family(&l.key.algorithm(), &algo));
    match same.or(recorded.first()) {
        Some(l) => HostKeyStatus::Changed {
            file: l.file.clone(),
            line: l.number,
            recorded_type: l.key.algorithm().as_str().to_string(),
        },
        None => HostKeyStatus::Unknown,
    }
}

pub(crate) fn fingerprint(key: &PublicKey) -> String {
    key.fingerprint(HashAlg::Sha256).to_string()
}

/// Append `key` for `host` to `path`, creating the file (and `~/.ssh`) if needed.
pub(crate) fn append(path: &Path, host: &str, port: u16, key: &PublicKey) -> std::io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let encoded = PublicKey::new(key.key_data().clone(), "")
        .to_openssh()
        .map_err(|e| std::io::Error::other(format!("cannot encode host key: {e}")))?;
    let mut file = std::fs::OpenOptions::new().read(true).append(true).create(true).open(path)?;
    let mut needs_newline = false;
    if file.seek(SeekFrom::End(-1)).is_ok() {
        let mut last = [0u8; 1];
        file.read_exact(&mut last)?;
        needs_newline = last[0] != b'\n';
    }
    let mut line = String::new();
    if needs_newline {
        line.push('\n');
    }
    line.push_str(&host_label(host, port));
    line.push(' ');
    line.push_str(encoded.trim());
    line.push('\n');
    file.write_all(line.as_bytes())?;
    file.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ED_A: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ";
    const ED_B: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIA6rWI3G1sz07DnfFlrouTcysQlj2P+jpNSOEWD9OJ3X";

    fn key(b64: &str) -> PublicKey {
        russh::keys::parse_public_key_base64(b64).unwrap()
    }

    fn file_with(text: &str) -> (tempfile::TempDir, Vec<PathBuf>) {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("known_hosts");
        std::fs::write(&p, text).unwrap();
        (d, vec![p])
    }

    #[test]
    fn plain_port_and_wildcards() {
        let (_d, f) = file_with(&format!(
            "# comment\nexample.org,10.0.0.1 ssh-ed25519 {ED_A}\n[example.org]:2222 ssh-ed25519 {ED_B} note\n*.lan,!bad.lan ssh-ed25519 {ED_A}\n"
        ));
        assert_eq!(check(&f, "example.org", 22, &key(ED_A)), HostKeyStatus::Known);
        assert_eq!(check(&f, "10.0.0.1", 22, &key(ED_A)), HostKeyStatus::Known);
        assert_eq!(check(&f, "example.org", 2222, &key(ED_B)), HostKeyStatus::Known);
        assert!(matches!(check(&f, "example.org", 2222, &key(ED_A)), HostKeyStatus::Changed { line: 3, .. }));
        assert!(matches!(check(&f, "example.org", 22, &key(ED_B)), HostKeyStatus::Changed { line: 2, .. }));
        assert_eq!(check(&f, "other.org", 22, &key(ED_A)), HostKeyStatus::Unknown);
        assert_eq!(check(&f, "nas.lan", 22, &key(ED_A)), HostKeyStatus::Known);
        assert_eq!(check(&f, "bad.lan", 22, &key(ED_A)), HostKeyStatus::Unknown);
    }

    #[test]
    fn hashed_and_revoked() {
        // HMAC-SHA1("host.example", salt) computed here so the vector is self-checking.
        let salt = b"0123456789abcdefghij";
        let mac = Hmac::<Sha1>::new_from_slice(salt).unwrap().chain_update(b"host.example").finalize().into_bytes();
        let hashed = format!("|1|{}|{}", BASE64.encode(salt), BASE64.encode(&mac));
        let (_d, f) = file_with(&format!("{hashed} ssh-ed25519 {ED_A}\n@revoked * ssh-ed25519 {ED_B}\n"));
        assert_eq!(check(&f, "host.example", 22, &key(ED_A)), HostKeyStatus::Known);
        assert_eq!(check(&f, "host.example2", 22, &key(ED_A)), HostKeyStatus::Unknown);
        assert!(matches!(check(&f, "anything", 22, &key(ED_B)), HostKeyStatus::Revoked { line: 2, .. }));
    }

    #[test]
    fn append_then_known() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("sub").join("known_hosts");
        append(&p, "h", 2200, &key(ED_A)).unwrap();
        std::fs::OpenOptions::new().append(true).open(&p).unwrap().write_all(b"# no newline at end").unwrap();
        append(&p, "h2", 22, &key(ED_B)).unwrap();
        let f = vec![p.clone()];
        assert_eq!(check(&f, "h", 2200, &key(ED_A)), HostKeyStatus::Known);
        assert_eq!(check(&f, "h2", 22, &key(ED_B)), HostKeyStatus::Known);
        assert_eq!(std::fs::read_to_string(&p).unwrap().lines().count(), 3);
        assert_eq!(known_algorithms(&f, "h2", 22), vec![Algorithm::Ed25519]);
    }

    #[test]
    fn known_algorithms_go_first() {
        let default =
            [Algorithm::Ed25519, Algorithm::Rsa { hash: Some(HashAlg::Sha512) }, Algorithm::Rsa { hash: None }];
        let got = prefer_known(&default, &[Algorithm::Rsa { hash: None }]);
        assert_eq!(got[2], Algorithm::Ed25519);
        assert!(matches!(got[0], Algorithm::Rsa { .. }));
    }
}
