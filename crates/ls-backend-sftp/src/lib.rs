//! SFTP backend for Lumiere Sync (spec §4.3 BE-1..BE-3, §5.4 XFER-12).
//!
//! * A pool of up to `max_connections` SSH connections, opened lazily. Parallel
//!   reads and writes are spread across them, because one SSH connection is
//!   bound by one CPU core and one TCP window.
//! * Within one read or write several SFTP requests are kept in flight
//!   (pipelining); the window is sized from goodput × round-trip time and
//!   respects `limits@openssh.com`.
//! * Host keys are verified against `known_hosts`; a changed key is never
//!   accepted.

mod backend;
mod conn;
mod errors;
mod known_hosts;
mod pool;
mod ssh_config;
mod window;

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

pub use backend::SftpBackend;
pub use ssh_config::{from_ssh_config, parse_ssh_config};

/// Answers one keyboard-interactive prompt: `(prompt, echo) -> answer`.
/// `None` cancels the login.
pub type PromptFn = Arc<dyn Fn(&str, bool) -> Option<String> + Send + Sync>;
/// Decides about an unknown host: `(host, key type, SHA256 fingerprint) -> trust?`.
pub type HostKeyPromptFn = Arc<dyn Fn(&str, &str, &str) -> bool + Send + Sync>;

#[derive(Clone)]
pub struct SftpConfig {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub auth: SftpAuth,
    /// `None` = `~/.ssh/known_hosts`.
    pub known_hosts: Option<PathBuf>,
    pub host_key_policy: HostKeyPolicy,
    /// Remote base folder. `""` = the server's default (home) folder, `"/"` = filesystem root.
    pub root: String,
    /// Upper bound of pooled SSH connections (default 4).
    pub max_connections: usize,
    pub connect_timeout: Duration,
    pub proxy_jump: Option<Box<SftpConfig>>,
}

impl SftpConfig {
    /// A configuration with the defaults: port 22, strict host keys, 4 connections.
    pub fn new(host: impl Into<String>, user: impl Into<String>, auth: SftpAuth) -> Self {
        Self {
            host: host.into(),
            port: 22,
            user: user.into(),
            auth,
            known_hosts: None,
            host_key_policy: HostKeyPolicy::Strict,
            root: String::new(),
            max_connections: 4,
            connect_timeout: Duration::from_secs(20),
            proxy_jump: None,
        }
    }
}

impl fmt::Debug for SftpConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SftpConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("auth", &self.auth)
            .field("known_hosts", &self.known_hosts)
            .field("host_key_policy", &self.host_key_policy)
            .field("root", &self.root)
            .field("max_connections", &self.max_connections)
            .field("connect_timeout", &self.connect_timeout)
            .field("proxy_jump", &self.proxy_jump)
            .finish()
    }
}

#[derive(Clone)]
pub enum SftpAuth {
    Password(String),
    /// OpenSSH, PEM (PKCS#1/PKCS#8) or PuTTY `.ppk` private key.
    KeyFile {
        path: PathBuf,
        passphrase: Option<String>,
    },
    /// The running SSH agent: `SSH_AUTH_SOCK` on Unix; the Windows OpenSSH
    /// agent pipe, then Pageant, on Windows.
    Agent,
    KeyboardInteractive(PromptFn),
}

/// Never prints a password or passphrase.
impl fmt::Debug for SftpAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SftpAuth::Password(_) => f.write_str("Password(<redacted>)"),
            SftpAuth::KeyFile { path, passphrase } => f
                .debug_struct("KeyFile")
                .field("path", path)
                .field("passphrase", &passphrase.as_ref().map(|_| "<redacted>"))
                .finish(),
            SftpAuth::Agent => f.write_str("Agent"),
            SftpAuth::KeyboardInteractive(_) => f.write_str("KeyboardInteractive(..)"),
        }
    }
}

#[derive(Clone)]
pub enum HostKeyPolicy {
    /// Unknown hosts are refused.
    Strict,
    /// Unknown host: the callback gets `(host, key type, SHA256 fingerprint)`;
    /// `true` trusts the key and appends it to `known_hosts`. A *changed* key
    /// is refused without asking.
    AskUnknown(HostKeyPromptFn),
    /// Accept every key. For tests only.
    AcceptAny,
}

impl fmt::Debug for HostKeyPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            HostKeyPolicy::Strict => "Strict",
            HostKeyPolicy::AskUnknown(_) => "AskUnknown(..)",
            HostKeyPolicy::AcceptAny => "AcceptAny",
        })
    }
}
