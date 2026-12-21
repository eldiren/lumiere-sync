use crate::{ConfigError, Paths, Result, write_atomic};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SftpAuthKind {
    #[default]
    Password,
    KeyFile,
    Agent,
    KeyboardInteractive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FtpSecurityKind {
    #[default]
    ExplicitTls,
    ImplicitTls,
    Plain,
}

/// BE-7/BE-8: which Storj access path a connection uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StorjMode {
    /// Native access grant: the encryption key stays on this computer.
    #[default]
    Native,
    /// S3 gateway: the key is shared with the gateway.
    Gateway,
    /// Gateway for uploads when upload bandwidth is the bottleneck, native otherwise.
    Automatic,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum RemoteKind {
    /// A bookmarked local folder.
    Local { path: String },
    Sftp {
        host: String,
        #[serde(default = "d22")]
        port: u16,
        user: String,
        #[serde(default)]
        auth: SftpAuthKind,
        #[serde(default)]
        key_file: String,
        /// The folder shown first. Empty: the one the server starts in.
        #[serde(default)]
        root: String,
        #[serde(default)]
        proxy_jump: String,
    },
    Ftp {
        host: String,
        #[serde(default = "d21")]
        port: u16,
        user: String,
        #[serde(default)]
        security: FtpSecurityKind,
        /// The folder shown first. Empty: the one the server starts in.
        #[serde(default)]
        root: String,
        /// SEC-3: a per-host exception pinned to one certificate (SHA-256, hex).
        #[serde(default)]
        pinned_cert_sha256: String,
    },
    S3 {
        /// aws, storj-gateway, backblaze-b2, cloudflare-r2, wasabi, minio, custom
        provider: String,
        #[serde(default)]
        endpoint: String,
        #[serde(default)]
        region: String,
        access_key: String,
        #[serde(default)]
        bucket: String,
        #[serde(default)]
        prefix: String,
    },
    Storj {
        #[serde(default)]
        mode: StorjMode,
        #[serde(default)]
        bucket: String,
        #[serde(default)]
        prefix: String,
        /// Gateway credentials, when the user supplied them.
        #[serde(default)]
        gateway_endpoint: String,
        #[serde(default)]
        gateway_access_key: String,
    },
}

fn d22() -> u16 {
    22
}
fn d21() -> u16 {
    21
}

impl RemoteKind {
    pub fn type_name(&self) -> &'static str {
        match self {
            RemoteKind::Local { .. } => "local",
            RemoteKind::Sftp { .. } => "sftp",
            RemoteKind::Ftp { .. } => "ftp",
            RemoteKind::S3 { .. } => "s3",
            RemoteKind::Storj { .. } => "storj",
        }
    }
    /// A server that opens in a folder of its own; its paths start at the server's `/`.
    pub fn has_start_folder(&self) -> bool {
        matches!(self, RemoteKind::Sftp { .. } | RemoteKind::Ftp { .. })
    }
    /// Names of the secrets this kind of remote may hold.
    pub fn secret_fields(&self) -> &'static [&'static str] {
        match self {
            RemoteKind::Local { .. } => &[],
            RemoteKind::Sftp { .. } => &["password", "key_passphrase"],
            RemoteKind::Ftp { .. } => &["password"],
            RemoteKind::S3 { .. } => &["secret_key", "session_token"],
            RemoteKind::Storj { .. } => &["access_grant", "gateway_secret_key"],
        }
    }
    /// One-line summary for lists; never contains secrets.
    pub fn summary(&self) -> String {
        match self {
            RemoteKind::Local { path } => path.clone(),
            RemoteKind::Sftp { host, port, user, .. } => {
                if *port == 22 {
                    format!("sftp://{user}@{host}")
                } else {
                    format!("sftp://{user}@{host}:{port}")
                }
            }
            RemoteKind::Ftp { host, port, user, security, .. } => {
                let scheme = if *security == FtpSecurityKind::Plain { "ftp" } else { "ftps" };
                if *port == 21 {
                    format!("{scheme}://{user}@{host}")
                } else {
                    format!("{scheme}://{user}@{host}:{port}")
                }
            }
            RemoteKind::S3 { provider, bucket, endpoint, .. } => {
                let b = if bucket.is_empty() { "(all buckets)" } else { bucket };
                if endpoint.is_empty() { format!("s3 {provider}: {b}") } else { format!("s3 {endpoint}: {b}") }
            }
            RemoteKind::Storj { mode, bucket, .. } => {
                let b = if bucket.is_empty() { "(all buckets)" } else { bucket };
                format!(
                    "storj ({}): {b}",
                    match mode {
                        StorjMode::Native => "native",
                        StorjMode::Gateway => "gateway",
                        StorjMode::Automatic => "automatic",
                    }
                )
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Remote {
    pub name: String,
    #[serde(flatten)]
    pub kind: RemoteKind,
    /// 0 = use the backend's default.
    #[serde(default)]
    pub max_connections: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Remotes {
    #[serde(default = "one")]
    pub version: u32,
    #[serde(default, rename = "remote")]
    pub list: Vec<Remote>,
    /// Entries of the file that cannot be used, each with the reason. They
    /// are not in `list`, so nothing connects through them, and they are
    /// written back unchanged by `save` so that a hand-edited file loses nothing.
    #[serde(skip)]
    pub rejected: Vec<RejectedRemote>,
}

/// An entry of the remotes file that was set aside when the file was read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RejectedRemote {
    pub remote: Remote,
    pub reason: String,
}

fn one() -> u32 {
    1
}

/// A remote name is used in `remote:path`, so keep it unambiguous (CLI-1):
/// at least two characters (a single letter is a Windows drive), no colon or slash.
pub fn validate_remote_name(name: &str) -> Result<()> {
    let ok = name.chars().count() >= 2
        && name.chars().all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | ' '))
        && !name.starts_with(['-', '.', ' '])
        && !name.ends_with(' ');
    if !ok {
        return Err(ConfigError::Invalid(format!(
            "remote name {name:?} is not usable: use at least two letters, digits, spaces, '-', '_' or '.'"
        )));
    }
    if ["local", "http", "https"].contains(&name.to_ascii_lowercase().as_str()) {
        return Err(ConfigError::Invalid(format!("{name:?} is reserved")));
    }
    Ok(())
}

impl Remotes {
    pub fn load(paths: &Paths) -> Result<Self> {
        let f = paths.remotes_file();
        let shown = f.display().to_string();
        match std::fs::read_to_string(&f) {
            Ok(t) => Self::parse(&t).map_err(|e| ConfigError::Parse(shown, e)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self { version: 1, ..Default::default() }),
            Err(e) => Err(ConfigError::Read(shown, e.to_string())),
        }
    }
    /// Read the text of a remotes file. The names in a file edited by hand
    /// are checked like names typed into the app: an entry whose name is not
    /// usable, or is the name of an earlier entry, goes to `rejected`.
    pub fn parse(text: &str) -> std::result::Result<Self, String> {
        let mut all: Self = toml::from_str(text).map_err(|e| e.to_string())?;
        for r in std::mem::take(&mut all.list) {
            let reason = match validate_remote_name(&r.name) {
                Err(e) => Some(e.to_string()),
                Ok(()) if all.get(&r.name).is_some() => {
                    Some(format!("there is more than one remote named {:?}", r.name))
                }
                Ok(()) => None,
            };
            match reason {
                Some(reason) => all.rejected.push(RejectedRemote { remote: r, reason }),
                None => all.list.push(r),
            }
        }
        Ok(all)
    }
    /// One line per entry that was set aside, for the user.
    pub fn problems(&self) -> Vec<String> {
        self.rejected.iter().map(|r| format!("Remote {:?} is ignored: {}", r.remote.name, r.reason)).collect()
    }
    pub fn save(&self, paths: &Paths) -> Result<()> {
        // Entries that were set aside go back into the file as they were.
        let mut whole = self.clone();
        whole.list.extend(std::mem::take(&mut whole.rejected).into_iter().map(|r| r.remote));
        let text = toml::to_string_pretty(&whole)
            .map_err(|e| ConfigError::Write(paths.remotes_file().display().to_string(), e.to_string()))?;
        write_atomic(&paths.remotes_file(), text.as_bytes())
    }
    pub fn get(&self, name: &str) -> Option<&Remote> {
        self.list.iter().find(|r| r.name.eq_ignore_ascii_case(name))
    }
    /// Add or replace by name.
    pub fn upsert(&mut self, r: Remote) -> Result<()> {
        validate_remote_name(&r.name)?;
        match self.list.iter_mut().find(|x| x.name.eq_ignore_ascii_case(&r.name)) {
            Some(slot) => *slot = r,
            None => self.list.push(r),
        }
        Ok(())
    }
    pub fn remove(&mut self, name: &str) -> Option<Remote> {
        let i = self.list.iter().position(|r| r.name.eq_ignore_ascii_case(name))?;
        Some(self.list.remove(i))
    }
    /// A name not yet taken, derived from `base` (used by imports).
    pub fn unique_name(&self, base: &str) -> String {
        let mut clean: String = base
            .chars()
            .map(|c| if c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | ' ') { c } else { '-' })
            .collect();
        clean = clean.trim_matches(['-', '.', ' ']).to_string();
        if clean.chars().count() < 2 || validate_remote_name(&clean).is_err() {
            clean = format!("remote-{clean}");
        }
        if self.get(&clean).is_none() {
            return clean;
        }
        (2..).map(|i| format!("{clean}-{i}")).find(|n| self.get(n).is_none()).unwrap_or(clean)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file edited by hand used to be taken as it was: a remote could be
    /// called `local`, `..` or `a:b`, or share its name with another.
    #[test]
    fn regression_names_in_a_hand_edited_file_are_checked() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path().to_path_buf());
        let entry = |name: &str, host: &str| {
            format!("[[remote]]\nname = {name:?}\ntype = \"sftp\"\nhost = {host:?}\nuser = \"u\"\n\n")
        };
        let text = [
            entry("good", "h1"),
            entry("local", "h2"),
            entry("a:b", "h3"),
            entry("GOOD", "h4"),
            entry("..", "h5"),
            entry("also good", "h6"),
        ]
        .concat();
        std::fs::create_dir_all(paths.remotes_file().parent().unwrap()).unwrap();
        std::fs::write(paths.remotes_file(), &text).unwrap();
        let r = Remotes::load(&paths).unwrap();
        let names: Vec<&str> = r.list.iter().map(|x| x.name.as_str()).collect();
        assert_eq!(names, ["good", "also good"]);
        let bad: Vec<&str> = r.rejected.iter().map(|x| x.remote.name.as_str()).collect();
        assert_eq!(bad, ["local", "a:b", "GOOD", ".."]);
        // Each is reported by name with its reason.
        let problems = r.problems();
        assert_eq!(problems.len(), 4);
        assert!(problems[0].contains("\"local\"") && problems[0].contains("reserved"), "{}", problems[0]);
        assert!(problems[2].contains("\"GOOD\"") && problems[2].contains("more than one"), "{}", problems[2]);
        // The first of two entries with one name is the one in use.
        assert!(matches!(&r.get("good").unwrap().kind, RemoteKind::Sftp { host, .. } if host == "h1"));
        assert!(r.get("local").is_none() && r.get("a:b").is_none());
        // Saving loses none of them, and reading again gives the same.
        r.save(&paths).unwrap();
        let again = Remotes::load(&paths).unwrap();
        assert_eq!(again, r);
        let saved = std::fs::read_to_string(paths.remotes_file()).unwrap();
        for host in ["h1", "h2", "h3", "h4", "h5", "h6"] {
            assert!(saved.contains(host), "{host} was dropped from the file");
        }
    }

    #[test]
    fn round_trip_has_no_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path().to_path_buf());
        let mut r = Remotes::load(&paths).unwrap();
        r.upsert(Remote {
            name: "media".into(),
            kind: RemoteKind::Sftp {
                host: "h".into(),
                port: 22,
                user: "u".into(),
                auth: SftpAuthKind::Password,
                key_file: String::new(),
                root: String::new(),
                proxy_jump: String::new(),
            },
            max_connections: 0,
        })
        .unwrap();
        r.upsert(Remote {
            name: "vault".into(),
            kind: RemoteKind::Storj {
                mode: StorjMode::Automatic,
                bucket: "b".into(),
                prefix: String::new(),
                gateway_endpoint: String::new(),
                gateway_access_key: String::new(),
            },
            max_connections: 0,
        })
        .unwrap();
        r.save(&paths).unwrap();
        let text = std::fs::read_to_string(paths.remotes_file()).unwrap();
        // The file names the *kind* of sign-in but has no field that could hold a credential.
        assert!(
            !text.contains("password =")
                && !text.contains("access_grant")
                && !text.contains("secret_key")
                && !text.contains("passphrase"),
            "{text}"
        );
        assert_eq!(Remotes::load(&paths).unwrap(), r);
        assert_eq!(r.get("MEDIA").unwrap().kind.summary(), "sftp://u@h");
    }

    #[test]
    fn names() {
        assert!(validate_remote_name("C").is_err(), "a single letter is a drive");
        assert!(validate_remote_name("a:b").is_err());
        assert!(validate_remote_name("a/b").is_err());
        assert!(validate_remote_name("local").is_err());
        assert!(validate_remote_name("my server-2").is_ok());
        let mut r = Remotes::default();
        r.upsert(Remote { name: "site".into(), kind: RemoteKind::Local { path: "/".into() }, max_connections: 0 })
            .unwrap();
        assert_eq!(r.unique_name("site"), "site-2");
        assert_eq!(r.unique_name("a:b/c"), "a-b-c");
        assert_eq!(r.unique_name("x"), "remote-x");
    }
}
