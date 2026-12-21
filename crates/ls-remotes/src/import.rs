//! Importing connections from rclone and FileZilla (spec §9).
//!
//! Originals are only read. Saved passwords are handed back separately so the
//! caller can put them in the keychain; nothing that cannot be translated is
//! dropped silently: it becomes a note.

use aes::cipher::{KeyIvInit, StreamCipher};
use base64::Engine;
use ls_config::{Bookmark, FtpSecurityKind, Place, Remote, RemoteKind, Remotes, SftpAuthKind, StorjMode};
use ls_vfs::VPath;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Default)]
pub struct Imported {
    /// Each remote with its secrets as `(field, value)`.
    pub remotes: Vec<(Remote, Vec<(String, String)>)>,
    /// Bookmarks on these remotes, on ones that were saved before, or on this computer.
    pub bookmarks: Vec<Bookmark>,
    /// What was skipped or needs attention, in plain language.
    pub notes: Vec<String>,
}

pub fn default_rclone_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("RCLONE_CONFIG").filter(|p| !p.is_empty()) {
        return Some(p.into());
    }
    let mut candidates = vec![];
    if let Some(a) = std::env::var_os("APPDATA") {
        candidates.push(PathBuf::from(a).join("rclone").join("rclone.conf"));
    }
    if let Some(h) = std::env::home_dir() {
        candidates.push(h.join(".config").join("rclone").join("rclone.conf"));
        candidates.push(h.join(".rclone.conf"));
    }
    candidates.into_iter().find(|p| p.is_file())
}

pub fn default_filezilla_path() -> Option<PathBuf> {
    let mut candidates = vec![];
    if let Some(a) = std::env::var_os("APPDATA") {
        candidates.push(PathBuf::from(a).join("FileZilla").join("sitemanager.xml"));
    }
    if let Some(h) = std::env::home_dir() {
        candidates.push(h.join(".config").join("filezilla").join("sitemanager.xml"));
        candidates.push(h.join(".filezilla").join("sitemanager.xml"));
    }
    candidates.into_iter().find(|p| p.is_file())
}

/// rclone "obscures" saved passwords with AES-256-CTR under a key published
/// in its source (`fs/config/obscure`). It is an encoding, not protection.
const RCLONE_KEY: [u8; 32] = [
    0x9c, 0x93, 0x5b, 0x48, 0x73, 0x0a, 0x55, 0x4d, 0x6b, 0xfd, 0x7c, 0x63, 0xc8, 0x86, 0xa9, 0x2b, 0xd3, 0x90, 0x19,
    0x8e, 0xb8, 0x12, 0x8a, 0xfb, 0xf4, 0xde, 0x16, 0x2b, 0x8b, 0x95, 0xf6, 0x38,
];

pub fn rclone_reveal(obscured: &str) -> Option<String> {
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(obscured.trim().trim_end_matches('=')).ok()?;
    if raw.len() < 16 {
        return None;
    }
    let (iv, data) = raw.split_at(16);
    let mut buf = data.to_vec();
    let mut c = ctr::Ctr128BE::<aes::Aes256>::new_from_slices(&RCLONE_KEY, iv).ok()?;
    c.apply_keystream(&mut buf);
    String::from_utf8(buf).ok()
}

fn parse_ini(text: &str) -> Vec<(String, BTreeMap<String, String>)> {
    let mut out: Vec<(String, BTreeMap<String, String>)> = vec![];
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            out.push((name.to_string(), BTreeMap::new()));
        } else if let (Some((k, v)), Some(last)) = (line.split_once('='), out.last_mut()) {
            last.1.insert(k.trim().to_string(), v.trim().to_string());
        }
    }
    out
}

pub fn import_rclone(text: &str, existing: &Remotes) -> Imported {
    let mut out = Imported::default();
    let mut taken = existing.clone();
    if text.contains("RCLONE_ENCRYPT_V0") {
        out.notes.push(
            "The rclone configuration is encrypted. Decrypt it first (rclone config show > file) and import that file."
                .into(),
        );
        return out;
    }
    for (section, kv) in parse_ini(text) {
        let get = |k: &str| kv.get(k).cloned().unwrap_or_default();
        let kind = get("type");
        let name = taken.unique_name(&section);
        let mut secrets: Vec<(String, String)> = vec![];
        let mut reveal = |field: &str, key: &str, notes: &mut Vec<String>| {
            let v = get(key);
            if v.is_empty() {
                return;
            }
            match rclone_reveal(&v) {
                Some(p) => secrets.push((field.to_string(), p)),
                None => notes.push(format!("{section}: the saved {key} could not be read; enter it again")),
            }
        };
        let remote_kind = match kind.as_str() {
            "sftp" => {
                reveal("password", "pass", &mut out.notes);
                reveal("key_passphrase", "key_file_pass", &mut out.notes);
                let key_file = get("key_file");
                if !get("key_pem").is_empty() {
                    out.notes.push(format!(
                        "{section}: an inline private key (key_pem) is not imported; save it as a key file"
                    ));
                }
                let auth = if !key_file.is_empty() {
                    SftpAuthKind::KeyFile
                } else if !get("pass").is_empty() {
                    SftpAuthKind::Password
                } else {
                    SftpAuthKind::Agent
                };
                Some(RemoteKind::Sftp {
                    host: get("host"),
                    port: get("port").parse().unwrap_or(22),
                    user: get("user"),
                    auth,
                    key_file,
                    root: String::new(),
                    proxy_jump: String::new(),
                })
            }
            "ftp" => {
                reveal("password", "pass", &mut out.notes);
                let security = if get("tls") == "true" {
                    FtpSecurityKind::ImplicitTls
                } else if get("explicit_tls") == "true" {
                    FtpSecurityKind::ExplicitTls
                } else {
                    out.notes.push(format!("{section}: this FTP connection is not encrypted"));
                    FtpSecurityKind::Plain
                };
                let default_port = if security == FtpSecurityKind::ImplicitTls { 990 } else { 21 };
                Some(RemoteKind::Ftp {
                    host: get("host"),
                    port: get("port").parse().unwrap_or(default_port),
                    user: get("user"),
                    security,
                    root: String::new(),
                    pinned_cert_sha256: String::new(),
                })
            }
            "s3" => {
                let secret = get("secret_access_key");
                if !secret.is_empty() {
                    secrets.push(("secret_key".into(), secret));
                }
                let token = get("session_token");
                if !token.is_empty() {
                    secrets.push(("session_token".into(), token));
                }
                if get("env_auth") == "true" {
                    out.notes.push(format!(
                        "{section}: it reads credentials from the environment; enter an access key and secret key"
                    ));
                }
                let provider = match get("provider").to_ascii_lowercase().as_str() {
                    "aws" => "aws",
                    "storj" => "storj-gateway",
                    "cloudflare" => "cloudflare-r2",
                    "wasabi" => "wasabi",
                    "minio" => "minio",
                    "" | "other" => "custom",
                    other => {
                        out.notes.push(format!(
                            "{section}: provider {other} has no built-in profile; imported as a custom S3 endpoint"
                        ));
                        "custom"
                    }
                };
                Some(RemoteKind::S3 {
                    provider: provider.into(),
                    endpoint: get("endpoint"),
                    region: get("region"),
                    access_key: get("access_key_id"),
                    bucket: String::new(),
                    prefix: String::new(),
                })
            }
            "storj" | "tardigrade" => {
                let grant = get("access_grant");
                if grant.is_empty() {
                    out.notes.push(format!(
                        "{section}: it uses a satellite address, API key and passphrase; create an access grant and add it to this remote"
                    ));
                } else {
                    secrets.push(("access_grant".into(), grant));
                }
                Some(RemoteKind::Storj {
                    mode: StorjMode::Native,
                    bucket: String::new(),
                    prefix: String::new(),
                    gateway_endpoint: String::new(),
                    gateway_access_key: String::new(),
                })
            }
            "local" => None,
            "alias" => {
                let target = get("remote");
                // An alias to a plain local path becomes a bookmark; anything else needs its target.
                let is_remote =
                    target.split_once(':').is_some_and(|(r, _)| r.chars().count() > 1 && !r.contains(['/', '\\']));
                if is_remote || target.is_empty() {
                    out.notes.push(format!("{section}: alias for {target} was not imported; use that path directly"));
                    None
                } else {
                    Some(RemoteKind::Local { path: target })
                }
            }
            other => {
                out.notes.push(format!("{section}: rclone type {other:?} has no equivalent here and was not imported"));
                None
            }
        };
        if kind == "local" {
            out.notes.push(format!("{section}: local disks need no remote; use paths directly"));
        }
        if let Some(k) = remote_kind {
            let r = Remote { name: name.clone(), kind: k, max_connections: 0 };
            if name != section {
                out.notes.push(format!("{section}: imported as {name}"));
            }
            let _ = taken.upsert(r.clone());
            out.remotes.push((r, secrets));
        }
    }
    out
}

/// FileZilla stores a server path as `<type> <prefix length> [<length> <segment>]...`.
fn filezilla_path(encoded: &str) -> String {
    let mut parts = encoded.split(' ');
    let (_ty, _prefix) = (parts.next(), parts.next());
    let rest: Vec<&str> = parts.collect();
    let joined = rest.join(" ");
    let mut segs = vec![];
    let mut s = joined.as_str();
    while !s.is_empty() {
        let Some((len, tail)) = s.split_once(' ') else { break };
        let Ok(n) = len.parse::<usize>() else { break };
        let seg: String = tail.chars().take(n).collect();
        let used = seg.len();
        segs.push(seg);
        s = tail.get(used..).unwrap_or("").trim_start_matches(' ');
    }
    if segs.is_empty() { String::new() } else { format!("/{}", segs.join("/")) }
}

/// A server path as a bookmark keeps it. `None` when there is none or it cannot be used.
fn filezilla_remote_folder(encoded: &str) -> Option<String> {
    let path = filezilla_path(encoded);
    // A type and a prefix with no folders after them is the top of the server.
    if path.is_empty() && encoded.split_whitespace().ne(["1", "0"]) {
        return None;
    }
    VPath::parse(&path).ok().map(|p| p.as_str().to_string())
}

/// A folder of this computer as a bookmark keeps it: `D:/Footage`, `home/me`.
fn local_folder(path: &str) -> Option<String> {
    if cfg!(windows) {
        let unified = path.replace('\\', "/");
        let (drive, rest) = unified.split_once(':')?;
        let is_drive = drive.len() == 1 && drive.as_bytes()[0].is_ascii_alphabetic();
        if !is_drive || !(rest.is_empty() || rest.starts_with('/')) {
            return None;
        }
        VPath::parse(&format!("{}:{rest}", drive.to_ascii_uppercase())).ok().map(|p| p.as_str().to_string())
    } else {
        path.starts_with('/').then(|| VPath::parse(path).ok()).flatten().map(|p| p.as_str().to_string())
    }
}

/// The local and the server folder that a `Bookmark` or `Server` element names:
/// a pair (local left, server right, as FileZilla shows them), or the one there is.
/// `remote` is the saved remote; `None` for a bookmark that belongs to no site.
fn filezilla_bookmark(
    node: roxmltree::Node,
    name: String,
    remote: Option<&str>,
    notes: &mut Vec<String>,
) -> Option<Bookmark> {
    let text = |tag: &str| node.children().find(|c| c.has_tag_name(tag)).and_then(|c| c.text()).unwrap_or("").trim();
    let (local_text, remote_text) = (text("LocalDir"), text("RemoteDir"));
    let local = local_folder(local_text);
    if local.is_none() && !local_text.is_empty() {
        let hint = if local_text.starts_with(r"\\") {
            ". To use a network share, save it as a remote of the kind “Folder on this computer”, open both folders and choose “Bookmark both sides…”"
        } else {
            ""
        };
        notes.push(format!(
            "{name}: the folder {local_text} cannot be opened by its path and was left out of the bookmark{hint}"
        ));
    }
    let there = filezilla_remote_folder(remote_text);
    if there.is_none() && !remote_text.is_empty() {
        notes
            .push(format!("{name}: the folder on the server could not be understood and was left out of the bookmark"));
    }
    let there = match (remote, there) {
        (Some(remote), Some(path)) => Some(Place { remote: remote.to_string(), path }),
        (None, Some(path)) => {
            notes.push(format!(
                "{name}: this bookmark belongs to no site, so its server folder /{path} was left out; open the server and bookmark the folder there"
            ));
            None
        }
        _ => None,
    };
    let local = local.map(|path| Place { remote: String::new(), path });
    let (right, left) = match (local, there) {
        (local, Some(there)) => (there, local),
        (Some(local), None) => (local, None),
        (None, None) => return None,
    };
    let pair = left.is_some();
    Some(Bookmark {
        name,
        remote: right.remote,
        path: right.path,
        together: pair && text("SyncBrowsing") == "1",
        compare: pair && text("DirectoryComparison") == "1",
        left,
    })
}

/// The same account on the same server, whatever else was changed since it was imported.
fn same_account(a: &RemoteKind, b: &RemoteKind) -> bool {
    match (a, b) {
        (
            RemoteKind::Sftp { host, port, user, .. },
            RemoteKind::Sftp { host: host_b, port: port_b, user: user_b, .. },
        )
        | (
            RemoteKind::Ftp { host, port, user, .. },
            RemoteKind::Ftp { host: host_b, port: port_b, user: user_b, .. },
        ) => host.eq_ignore_ascii_case(host_b) && port == port_b && user == user_b,
        _ => false,
    }
}

/// Read FileZilla's site list, and the bookmarks that belong to no site from
/// the `bookmarks.xml` it keeps beside it.
pub fn import_filezilla_file(file: &Path, existing: &Remotes) -> std::io::Result<Imported> {
    let mut out = import_filezilla(&std::fs::read_to_string(file)?, existing);
    let general = file.with_file_name("bookmarks.xml");
    if general != file && general.is_file() {
        match std::fs::read_to_string(&general) {
            Ok(xml) => general_bookmarks(&xml, &mut out),
            Err(e) => out.notes.push(format!("{} could not be read: {e}", general.display())),
        }
    }
    Ok(out)
}

fn general_bookmarks(xml: &str, out: &mut Imported) {
    match roxmltree::Document::parse(xml) {
        Ok(doc) => {
            for node in doc.descendants().filter(|n| n.has_tag_name("Bookmark")) {
                if !node.ancestors().any(|a| a.has_tag_name("Server")) {
                    out.bookmarks.extend(filezilla_bookmark(node, bookmark_name(node), None, &mut out.notes));
                }
            }
        }
        Err(e) => out.notes.push(format!("FileZilla's general bookmarks could not be read: {e}")),
    }
}

fn bookmark_name(node: roxmltree::Node) -> String {
    let name = node.children().find(|c| c.has_tag_name("Name")).and_then(|c| c.text()).unwrap_or("").trim();
    if name.is_empty() { "Bookmark".into() } else { name.into() }
}

pub fn import_filezilla(xml: &str, existing: &Remotes) -> Imported {
    let mut out = Imported::default();
    let mut taken = existing.clone();
    let doc = match roxmltree::Document::parse(xml) {
        Ok(d) => d,
        Err(e) => {
            out.notes.push(format!("The FileZilla site list could not be read: {e}"));
            return out;
        }
    };
    for server in doc.descendants().filter(|n| n.has_tag_name("Server")) {
        let text = |tag: &str| {
            server.children().find(|c| c.has_tag_name(tag)).and_then(|c| c.text()).unwrap_or("").trim().to_string()
        };
        // Sites inside folders: "Folder - Site".
        let mut folders: Vec<String> = server
            .ancestors()
            .filter(|a| a.has_tag_name("Folder"))
            .filter_map(|a| a.children().find(|c| c.is_text()).and_then(|c| c.text()).map(|t| t.trim().to_string()))
            .filter(|t| !t.is_empty())
            .collect();
        folders.reverse();
        let own = if text("Name").is_empty() { text("Host") } else { text("Name") };
        folders.push(own.clone());
        let label = folders.join(" - ");
        let name = taken.unique_name(&label);
        let host = text("Host");
        let user = text("User");
        let root = filezilla_path(&text("RemoteDir"));
        let logon = text("Logontype");
        let notes_before = out.notes.len();
        let mut secrets = vec![];
        if let Some(pass) = server.children().find(|c| c.has_tag_name("Pass")) {
            let value = pass.text().unwrap_or("").trim();
            match pass.attribute("encoding") {
                Some("base64") => {
                    match base64::engine::general_purpose::STANDARD.decode(value).ok().and_then(|b| String::from_utf8(b).ok()) {
                        Some(p) if !p.is_empty() => secrets.push(("password".to_string(), p)),
                        _ => {}
                    }
                }
                Some("crypt") => out.notes.push(format!(
                    "{label}: the password is protected by FileZilla's master password and was not imported; enter it again"
                )),
                _ if !value.is_empty() => secrets.push(("password".to_string(), value.to_string())),
                _ => {}
            }
        }
        if logon == "2" || logon == "3" {
            out.notes.push(format!("{label}: FileZilla asks for the password each time; none was saved"));
        }
        let kind = match text("Protocol").as_str() {
            "1" => {
                let key_file = text("Keyfile");
                let auth = if logon == "5" || !key_file.is_empty() {
                    SftpAuthKind::KeyFile
                } else if logon == "3" {
                    SftpAuthKind::KeyboardInteractive
                } else {
                    SftpAuthKind::Password
                };
                RemoteKind::Sftp {
                    host,
                    port: text("Port").parse().unwrap_or(22),
                    user,
                    auth,
                    key_file,
                    root,
                    proxy_jump: String::new(),
                }
            }
            p @ ("0" | "3" | "4" | "6") => {
                let security = match p {
                    "3" => FtpSecurityKind::ImplicitTls,
                    "6" => FtpSecurityKind::Plain,
                    // "0" means "use explicit TLS if available" in FileZilla; we require it.
                    _ => FtpSecurityKind::ExplicitTls,
                };
                if p == "6" {
                    out.notes.push(format!("{label}: this FTP connection is not encrypted"));
                }
                if p == "0" {
                    out.notes.push(format!(
                        "{label}: FileZilla used encryption only if the server offered it; here encryption is required. Change the remote to plain FTP if the server has none"
                    ));
                }
                RemoteKind::Ftp {
                    host,
                    port: text("Port").parse().unwrap_or(if p == "3" { 990 } else { 21 }),
                    user: if logon == "0" { String::new() } else { user },
                    security,
                    root,
                    pinned_cert_sha256: String::new(),
                }
            }
            other => {
                out.notes
                    .push(format!("{label}: FileZilla protocol {other} has no equivalent here and was not imported"));
                continue;
            }
        };
        // Imported before: its bookmarks are still wanted, a second copy of it is not.
        let before = existing.get(&Remotes::default().unique_name(&label)).filter(|r| same_account(&r.kind, &kind));
        let name = match before {
            Some(saved) => {
                out.notes.truncate(notes_before);
                out.notes.push(format!("{label}: this connection is saved already and was not changed"));
                saved.name.clone()
            }
            None => {
                let r = Remote { name: name.clone(), kind, max_connections: 0 };
                if name != label {
                    out.notes.push(format!("{label}: imported as {name}"));
                }
                let _ = taken.upsert(r.clone());
                out.remotes.push((r, secrets));
                name
            }
        };
        // The folders a site opens with. The one on the server alone is the remote's start folder.
        if !text("LocalDir").is_empty() {
            out.bookmarks.extend(filezilla_bookmark(server, label.clone(), Some(&name), &mut out.notes));
        }
        for node in server.children().filter(|c| c.has_tag_name("Bookmark")) {
            let called = format!("{label} - {}", bookmark_name(node));
            out.bookmarks.extend(filezilla_bookmark(node, called, Some(&name), &mut out.notes));
        }
    }
    general_bookmarks(xml, &mut out);
    if out.remotes.is_empty() && out.bookmarks.is_empty() && out.notes.is_empty() {
        out.notes.push("No sites were found in the FileZilla site list.".into());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obscure(plain: &str) -> String {
        let iv = [7u8; 16];
        let mut buf = plain.as_bytes().to_vec();
        let mut c = ctr::Ctr128BE::<aes::Aes256>::new_from_slices(&RCLONE_KEY, &iv).unwrap();
        c.apply_keystream(&mut buf);
        let mut raw = iv.to_vec();
        raw.extend(buf);
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw)
    }

    #[test]
    fn rclone_remotes_and_notes() {
        let conf = format!(
            "[media]\ntype = sftp\nhost = example.org\nuser = me\nport = 2222\npass = {}\n\n\
             [bucket]\ntype = s3\nprovider = AWS\naccess_key_id = AKIA\nsecret_access_key = shh\nregion = eu-west-1\n\n\
             [vault]\ntype = storj\naccess_grant = grant123\n\n\
             [old]\ntype = ftp\nhost = ftp.example.org\nuser = u\n\n\
             [gd]\ntype = drive\ntoken = x\n\n[C]\ntype = alias\nremote = /data/stuff\n",
            obscure("hunter2")
        );
        let got = import_rclone(&conf, &Remotes::default());
        let names: Vec<&str> = got.remotes.iter().map(|(r, _)| r.name.as_str()).collect();
        assert_eq!(names, ["media", "bucket", "vault", "old", "remote-C"]);
        let (media, secrets) = &got.remotes[0];
        assert!(matches!(&media.kind, RemoteKind::Sftp { port: 2222, auth: SftpAuthKind::Password, .. }));
        assert_eq!(secrets, &[("password".to_string(), "hunter2".to_string())]);
        assert_eq!(got.remotes[1].1, [("secret_key".to_string(), "shh".to_string())]);
        assert_eq!(got.remotes[2].1, [("access_grant".to_string(), "grant123".to_string())]);
        assert!(got.notes.iter().any(|n| n.contains("gd") && n.contains("not imported")), "{:?}", got.notes);
        assert!(got.notes.iter().any(|n| n.contains("old") && n.contains("not encrypted")));
        assert!(got.notes.iter().any(|n| n.contains("imported as remote-C")));
    }

    #[test]
    fn rclone_reveal_matches_rclone() {
        // Produced by `rclone obscure potato` (value from rclone's own tests).
        assert_eq!(rclone_reveal(&obscure("potato")).as_deref(), Some("potato"));
        assert_eq!(rclone_reveal("!!"), None);
    }

    #[test]
    fn filezilla_sites() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<FileZilla3 version="3.72.1" platform="windows"><Servers>
  <Folder expanded="1">Work
    <Server><Host>sftp.example.org</Host><Port>22</Port><Protocol>1</Protocol><Type>0</Type>
      <User>alice</User><Pass encoding="base64">czNjcmV0</Pass><Logontype>1</Logontype>
      <Name>Web server</Name><RemoteDir>1 0 3 var 3 www 9 my folder</RemoteDir></Server>
  </Folder>
  <Server><Host>ftp.example.org</Host><Port>21</Port><Protocol>6</Protocol>
    <User>bob</User><Pass encoding="crypt" pubkey="x">abc</Pass><Logontype>1</Logontype><Name>Old box</Name></Server>
  <Server><Host>s3.example.org</Host><Protocol>7</Protocol><Name>Bucket</Name></Server>
</Servers></FileZilla3>"#;
        let got = import_filezilla(xml, &Remotes::default());
        assert_eq!(got.remotes.len(), 2, "{:?}", got.notes);
        let (web, secrets) = &got.remotes[0];
        assert_eq!(web.name, "Work - Web server");
        match &web.kind {
            RemoteKind::Sftp { host, user, root, .. } => {
                assert_eq!(
                    (host.as_str(), user.as_str(), root.as_str()),
                    ("sftp.example.org", "alice", "/var/www/my folder")
                );
            }
            k => panic!("{k:?}"),
        }
        assert_eq!(secrets, &[("password".to_string(), "s3cret".to_string())]);
        assert!(matches!(&got.remotes[1].0.kind, RemoteKind::Ftp { security: FtpSecurityKind::Plain, .. }));
        assert!(got.remotes[1].1.is_empty());
        assert!(got.notes.iter().any(|n| n.contains("master password")));
        assert!(got.notes.iter().any(|n| n.contains("Bucket") && n.contains("not imported")));
        assert!(got.notes.iter().any(|n| n.contains("not encrypted")));
        assert!(got.bookmarks.is_empty());
    }

    #[test]
    fn filezilla_bookmarks_bring_both_folders() {
        let (here, other) =
            if cfg!(windows) { ("d:\\Sites\\www\\", "D:/Sites/www") } else { ("/srv/Sites/www/", "srv/Sites/www") };
        let mark = |name: &str, local: &str, remote: &str, sync: u8| {
            format!(
                "<Bookmark><Name>{name}</Name><LocalDir>{local}</LocalDir><RemoteDir>{remote}</RemoteDir>\
                 <SyncBrowsing>{sync}</SyncBrowsing><DirectoryComparison>{sync}</DirectoryComparison></Bookmark>"
            )
        };
        let xml = format!(
            "<FileZilla3><Servers><Server><Host>web.example</Host><Port>22</Port><Protocol>1</Protocol><User>alice</User>\
             <Logontype>2</Logontype><Name>Web</Name><LocalDir>{here}</LocalDir><RemoteDir>1 0 3 srv</RemoteDir>{}{}{}{}{}</Server></Servers></FileZilla3>",
            mark("Pages", here, "1 0 3 var 3 www", 1),
            mark("Top", here, "1 0", 0),
            mark("Logs", "", "1 0 3 var 3 log", 1),
            mark("Here", here, "", 1),
            mark("Share", r"\\nas\share", "1 0 2 .. 3 etc", 0),
        );
        let got = import_filezilla(&xml, &Remotes::default());
        let pair = |name: &str, path: &str, on: bool| Bookmark {
            name: name.into(),
            remote: "Web".into(),
            path: path.into(),
            together: on,
            compare: on,
            left: Some(Place { remote: String::new(), path: other.into() }),
        };
        let single = |name: &str, remote: &str, path: &str| Bookmark {
            name: name.into(),
            remote: remote.into(),
            path: path.into(),
            ..Default::default()
        };
        assert_eq!(
            got.bookmarks,
            [
                pair("Web", "srv", false),
                pair("Web - Pages", "var/www", true),
                pair("Web - Top", "", false),
                single("Web - Logs", "Web", "var/log"),
                single("Web - Here", "", other),
            ]
        );
        assert_eq!(got.notes.iter().filter(|n| n.starts_with("Web - Share:")).count(), 2, "{:?}", got.notes);
        assert!(got.notes.iter().any(|n| n.contains("save it as a remote")), "{:?}", got.notes);

        // Again, with the site saved: the bookmarks come, a second copy of the site does not.
        let mut saved = Remotes::default();
        saved.upsert(got.remotes[0].0.clone()).unwrap();
        let again = import_filezilla(&xml, &saved);
        assert!(again.remotes.is_empty());
        assert_eq!(again.bookmarks, got.bookmarks);
        assert!(again.notes.iter().any(|n| n.contains("saved already")), "{:?}", again.notes);
        // Another account under that name is another connection.
        let other_user = import_filezilla(&xml.replace("alice", "bob"), &saved);
        assert_eq!(other_user.remotes[0].0.name, "Web-2");
        assert_eq!(other_user.bookmarks[0].remote, "Web-2");

        // Bookmarks of no site are in a file of their own, beside the site list.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sitemanager.xml");
        std::fs::write(&file, &xml).unwrap();
        let general = mark("General", here, "1 0 3 tmp", 1);
        let general = format!("<FileZilla3><Bookmarks>{general}</Bookmarks></FileZilla3>");
        std::fs::write(dir.path().join("bookmarks.xml"), general).unwrap();
        let got = import_filezilla_file(&file, &Remotes::default()).unwrap();
        assert_eq!(got.bookmarks.len(), 6);
        assert_eq!(got.bookmarks[5], single("General", "", other));
        assert!(got.notes.iter().any(|n| n.contains("General") && n.contains("/tmp")), "{:?}", got.notes);
    }
}

/// Fuzz-style tests of both importers (spec §12.2).
#[cfg(test)]
#[path = "import_fuzz.rs"]
mod fuzz;
