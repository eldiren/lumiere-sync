//! One SSH connection with an SFTP channel on it: transport, host-key
//! verification, authentication and feature detection.

use crate::errors::{is_connection_error, map_sftp, map_ssh};
use crate::known_hosts::{self, HostKeyStatus};
use crate::window::Window;
use crate::{HostKeyPolicy, SftpAuth, SftpConfig};
use futures::FutureExt;
use futures::future::BoxFuture;
use ls_vfs::{Error, ErrorKind, Result};
use russh::client;
use russh::keys::agent::AgentIdentity;
use russh::keys::agent::client::AgentClient;
use russh::keys::ssh_key::{Algorithm, PublicKey};
use russh::keys::{PrivateKey, PrivateKeyWithHashAlg, PublicKeyOrCertificate};
use russh_sftp::client::RawSftpSession;
use russh_sftp::client::error::Error as SftpError;
use russh_sftp::client::rawsession::Limits;
use russh_sftp::extensions;
use russh_sftp::protocol::{FileAttributes, OpenFlags, SftpHandle};
use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Request size used when the server does not announce `limits@openssh.com`.
/// Every SFTP server must accept 32 KiB of payload (draft-ietf-secsh-filexfer-02 §3).
const DEFAULT_IO_LEN: u32 = 32 * 1024;
/// We never ask for more than this per request, whatever the server allows.
const MAX_IO_LEN: u64 = 1 << 20;
/// Bytes of framing around the payload of a write request (type, id, handle, offset, lengths).
const WRITE_OVERHEAD: u64 = 1024;
/// Largest SFTP packet we accept from the server.
const MAX_REPLY_PACKET: u32 = 4 << 20;
const REQUEST_TIMEOUT_SECS: u64 = 30;
/// Twice what a reading stream keeps on its way, so the channel is never what holds it back.
const SSH_WINDOW: u32 = 64 << 20;
const KEEPALIVE: Duration = Duration::from_secs(30);
const MAX_JUMPS: usize = 8;
/// Extra time the handshake may take when a person is asked about a host key.
const PROMPT_ALLOWANCE: Duration = Duration::from_secs(300);
const COPY_DATA: &str = "copy-data";

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// State shared by all pooled connections of one backend.
pub(crate) struct Shared {
    pub cfg: SftpConfig,
    /// Decrypted key files; deriving the key again for every pooled connection would be slow.
    keys: Mutex<HashMap<PathBuf, Arc<PrivateKey>>>,
    /// Serialises host-key questions so the user is asked once, not once per connection.
    host_gate: tokio::sync::Mutex<()>,
    /// Keys accepted during this session (covers a read-only known_hosts file).
    trusted: Mutex<Vec<(String, PublicKey)>>,
}

impl Shared {
    pub(crate) fn new(cfg: SftpConfig) -> Self {
        Self {
            cfg,
            keys: Mutex::new(HashMap::new()),
            host_gate: tokio::sync::Mutex::new(()),
            trusted: Mutex::new(Vec::new()),
        }
    }

    fn is_session_trusted(&self, label: &str, key: &PublicKey) -> bool {
        lock(&self.trusted).iter().any(|(l, k)| l == label && k.key_data() == key.key_data())
    }

    async fn load_key(&self, path: &Path, passphrase: Option<&str>) -> Result<Arc<PrivateKey>> {
        if let Some(k) = lock(&self.keys).get(path) {
            return Ok(k.clone());
        }
        let shown = path.display().to_string();
        let text = tokio::fs::read_to_string(path).await.map_err(|e| {
            let kind = Error::from(std::io::Error::from(e.kind())).kind;
            Error::new(kind, format!("cannot read key file {shown}: {e}"))
        })?;
        let pass = passphrase.map(str::to_owned);
        // Key derivation (bcrypt, Argon2 for .ppk) is deliberately slow; keep it off the async threads.
        let decoded = tokio::task::spawn_blocking(move || russh::keys::decode_secret_key(&text, pass.as_deref()))
            .await
            .map_err(|_| Error::other(format!("loading key file {shown} was interrupted")))?;
        let key = decoded.map_err(|e| {
            let msg = match (&e, passphrase.is_some()) {
                (russh::keys::Error::KeyIsEncrypted, false) => {
                    format!("key file {shown} is encrypted and no passphrase was given")
                }
                (_, true) => format!("cannot open key file {shown} (wrong passphrase or unsupported format): {e}"),
                (_, false) => format!("cannot load key file {shown}: {e}"),
            };
            Error::new(ErrorKind::Auth, msg)
        })?;
        let key = Arc::new(key);
        lock(&self.keys).insert(path.to_path_buf(), key.clone());
        Ok(key)
    }
}

#[derive(Debug)]
pub(crate) struct HandlerError(russh::Error);

impl From<russh::Error> for HandlerError {
    fn from(e: russh::Error) -> Self {
        Self(e)
    }
}

/// russh callbacks for one connection: decides whether the server's key is trusted.
pub(crate) struct ClientHandler {
    shared: Arc<Shared>,
    host: String,
    port: u16,
    known_hosts: Option<PathBuf>,
    policy: HostKeyPolicy,
    /// Why the key was refused; russh itself only reports "unknown key".
    verdict: Arc<Mutex<Option<Error>>>,
}

impl ClientHandler {
    fn refuse(&self, msg: String) -> std::result::Result<bool, HandlerError> {
        *lock(&self.verdict) = Some(Error::new(ErrorKind::Untrusted, msg));
        Ok(false)
    }
}

impl client::Handler for ClientHandler {
    type Error = HandlerError;

    async fn check_server_key(&mut self, offered: &PublicKeyOrCertificate) -> std::result::Result<bool, HandlerError> {
        if matches!(self.policy, HostKeyPolicy::AcceptAny) {
            return Ok(true);
        }
        let label = known_hosts::host_label(&self.host, self.port);
        let key = match offered {
            PublicKeyOrCertificate::PublicKey { key, .. } => key.clone(),
            PublicKeyOrCertificate::Certificate(_) => {
                return self.refuse(format!(
                    "{label} presented a host certificate, which is not supported; the connection was refused"
                ));
            }
        };
        let key_type = key.algorithm().as_str().to_string();
        let fp = known_hosts::fingerprint(&key);
        let user_file = self.known_hosts.clone().or_else(known_hosts::default_path);
        let files = known_hosts::lookup_files(user_file.as_deref());

        match known_hosts::check(&files, &self.host, self.port, &key) {
            HostKeyStatus::Known => return Ok(true),
            HostKeyStatus::Changed { file, line, recorded_type } => {
                return self.refuse(format!(
                    "THE HOST KEY OF {label} HAS CHANGED. {} line {line} records a different {recorded_type} key; \
                     the server now presents {key_type} {fp}. Someone may be intercepting the connection, or the \
                     server was reinstalled. The connection was refused and the key was not accepted. If the change \
                     is expected, remove the old entry from known_hosts and connect again.",
                    file.display()
                ));
            }
            HostKeyStatus::Revoked { file, line } => {
                return self.refuse(format!(
                    "the host key {key_type} {fp} presented by {label} is marked as revoked in {} line {line}; \
                     the connection was refused",
                    file.display()
                ));
            }
            HostKeyStatus::Unknown => {}
        }
        if self.shared.is_session_trusted(&label, &key) {
            return Ok(true);
        }
        let ask = match &self.policy {
            HostKeyPolicy::AskUnknown(ask) => ask.clone(),
            _ => {
                return self.refuse(format!(
                    "{label} is not in known_hosts (it presents {key_type} {fp}); refusing to connect to an unknown host"
                ));
            }
        };
        let _gate = self.shared.host_gate.lock().await;
        // Another pooled connection may have settled this while we waited.
        if self.shared.is_session_trusted(&label, &key)
            || known_hosts::check(&files, &self.host, self.port, &key) == HostKeyStatus::Known
        {
            return Ok(true);
        }
        let (l, t, f) = (label.clone(), key_type.clone(), fp.clone());
        // The callback usually shows a dialog and blocks until the user answers.
        let accepted = tokio::task::spawn_blocking(move || ask(&l, &t, &f)).await.unwrap_or(false);
        if !accepted {
            return self.refuse(format!("the host key of {label} ({key_type} {fp}) was not accepted"));
        }
        lock(&self.shared.trusted).push((label, key.clone()));
        if let Some(path) = user_file {
            // If the file cannot be written the key stays trusted for this session only.
            let _ = known_hosts::append(&path, &self.host, self.port, &key);
        }
        Ok(true)
    }
}

type SshHandle = client::Handle<ClientHandler>;

struct Ssh {
    handle: SshHandle,
    /// Jump-host connections this one is tunnelled through, outermost first.
    jumps: Vec<SshHandle>,
}

fn connect_ssh<'a>(shared: &'a Arc<Shared>, cfg: &'a SftpConfig, depth: usize) -> BoxFuture<'a, Result<Ssh>> {
    async move {
        if depth > MAX_JUMPS {
            return Err(Error::other("too many chained jump hosts"));
        }
        let target = known_hosts::host_label(&cfg.host, cfg.port);
        let user_file = cfg.known_hosts.clone().or_else(known_hosts::default_path);
        let files = known_hosts::lookup_files(user_file.as_deref());
        let known = known_hosts::known_algorithms(&files, &cfg.host, cfg.port);

        let mut config = client::Config {
            nodelay: true,
            window_size: SSH_WINDOW,
            keepalive_interval: Some(KEEPALIVE),
            keepalive_max: 3,
            ..Default::default()
        };
        let default_keys: Vec<Algorithm> = config.preferred.key.to_vec();
        config.preferred.key = Cow::Owned(known_hosts::prefer_known(&default_keys, &known));
        let config = Arc::new(config);

        let verdict = Arc::new(Mutex::new(None));
        let handler = ClientHandler {
            shared: shared.clone(),
            host: cfg.host.clone(),
            port: cfg.port,
            known_hosts: cfg.known_hosts.clone(),
            policy: cfg.host_key_policy.clone(),
            verdict: verdict.clone(),
        };
        let handshake_limit = match cfg.host_key_policy {
            HostKeyPolicy::AskUnknown(_) => cfg.connect_timeout + PROMPT_ALLOWANCE,
            _ => cfg.connect_timeout,
        };
        let timed_out = || Error::new(ErrorKind::Transient, format!("connecting to {target} timed out"));

        let mut jumps = Vec::new();
        let handshake = match &cfg.proxy_jump {
            None => {
                let tcp = tokio::time::timeout(
                    cfg.connect_timeout,
                    tokio::net::TcpStream::connect((cfg.host.as_str(), cfg.port)),
                )
                .await
                .map_err(|_| timed_out())?
                .map_err(|e| Error::from(e).context(format!("cannot connect to {target}")))?;
                // Small SFTP requests must not wait for Nagle's algorithm.
                let _ = tcp.set_nodelay(true);
                tokio::time::timeout(handshake_limit, client::connect_stream(config, tcp, handler)).await
            }
            Some(jump_cfg) => {
                let jump = connect_ssh(shared, jump_cfg, depth + 1).await.map_err(|e| {
                    e.context(format!("jump host {}", known_hosts::host_label(&jump_cfg.host, jump_cfg.port)))
                })?;
                let channel = jump
                    .handle
                    .channel_open_direct_tcpip(cfg.host.clone(), u32::from(cfg.port), "127.0.0.1", 0)
                    .await
                    .map_err(|e| map_ssh(e, &format!("jump host could not reach {target}")))?;
                jumps = jump.jumps;
                jumps.push(jump.handle);
                tokio::time::timeout(handshake_limit, client::connect_stream(config, channel.into_stream(), handler))
                    .await
            }
        };
        let mut handle = match handshake {
            Err(_) => return Err(timed_out()),
            Ok(Ok(h)) => h,
            Ok(Err(HandlerError(e))) => {
                let refused = lock(&verdict).take();
                return Err(refused.unwrap_or_else(|| map_ssh(e, &format!("SSH handshake with {target} failed"))));
            }
        };
        authenticate(shared, cfg, &mut handle).await?;
        Ok(Ssh { handle, jumps })
    }
    .boxed()
}

async fn rsa_hash(handle: &SshHandle, key_algorithm: &Algorithm) -> Result<Option<russh::keys::HashAlg>> {
    if !key_algorithm.clone().is_rsa() {
        return Ok(None);
    }
    Ok(handle.best_supported_rsa_hash().await.map_err(|e| map_ssh(e, "negotiating RSA signature type"))?.flatten())
}

async fn authenticate(shared: &Arc<Shared>, cfg: &SftpConfig, handle: &mut SshHandle) -> Result<()> {
    let who = format!("{}@{}", cfg.user, known_hosts::host_label(&cfg.host, cfg.port));
    let fail = |e: russh::Error| map_ssh(e, &format!("authentication of {who}"));
    let (ok, method) = match &cfg.auth {
        SftpAuth::Password(password) => (
            handle.authenticate_password(cfg.user.clone(), password.clone()).await.map_err(fail)?.success(),
            "password",
        ),
        SftpAuth::KeyFile { path, passphrase } => {
            let key = shared.load_key(path, passphrase.as_deref()).await?;
            let hash = rsa_hash(handle, &key.algorithm()).await?;
            let r = handle.authenticate_publickey(cfg.user.clone(), PrivateKeyWithHashAlg::new(key, hash)).await;
            (r.map_err(fail)?.success(), "key file")
        }
        SftpAuth::Agent => (auth_agent(handle, &cfg.user).await?, "SSH agent"),
        SftpAuth::KeyboardInteractive(prompt) => {
            let mut reply =
                handle.authenticate_keyboard_interactive_start(cfg.user.clone(), None::<String>).await.map_err(fail)?;
            let mut ok = false;
            // A server may ask several rounds (password, then a one-time code).
            for _ in 0..20 {
                match reply {
                    client::KeyboardInteractiveAuthResponse::Success => {
                        ok = true;
                        break;
                    }
                    client::KeyboardInteractiveAuthResponse::Failure { .. } => break,
                    client::KeyboardInteractiveAuthResponse::InfoRequest { instructions, prompts, .. } => {
                        let mut answers = Vec::with_capacity(prompts.len());
                        for (i, p) in prompts.into_iter().enumerate() {
                            let text = if i == 0 && !instructions.trim().is_empty() {
                                format!("{}\n{}", instructions.trim(), p.prompt)
                            } else {
                                p.prompt
                            };
                            let prompt = prompt.clone();
                            let answer =
                                tokio::task::spawn_blocking(move || prompt(&text, p.echo)).await.unwrap_or(None);
                            match answer {
                                Some(a) => answers.push(a),
                                None => {
                                    return Err(Error::new(
                                        ErrorKind::Cancelled,
                                        format!("login of {who} was cancelled"),
                                    ));
                                }
                            }
                        }
                        reply = handle.authenticate_keyboard_interactive_respond(answers).await.map_err(fail)?;
                    }
                }
            }
            (ok, "keyboard-interactive")
        }
    };
    if ok {
        Ok(())
    } else {
        Err(Error::new(ErrorKind::Auth, format!("the server rejected the {method} login of {who}")))
    }
}

/// Offer every plain key the agent holds. `None` = the agent could not be used at all.
async fn try_agent<S>(handle: &mut SshHandle, user: &str, mut agent: AgentClient<S>) -> Result<Option<bool>>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    let Ok(identities) = agent.request_identities().await else { return Ok(None) };
    for identity in identities {
        // Certificates held by an agent are not offered; their plain keys are.
        let AgentIdentity::PublicKey { key, .. } = identity else { continue };
        let hash = rsa_hash(handle, &key.algorithm()).await?;
        // A key the agent refuses to sign with is skipped, like a key the server rejects.
        if let Ok(result) = handle.authenticate_publickey_with(user.to_string(), key, hash, &mut agent).await
            && result.success()
        {
            return Ok(Some(true));
        }
        if handle.is_closed() {
            return Err(Error::new(
                ErrorKind::Transient,
                "the server closed the connection during agent authentication",
            ));
        }
    }
    Ok(Some(false))
}

#[cfg(unix)]
async fn auth_agent(handle: &mut SshHandle, user: &str) -> Result<bool> {
    let agent = AgentClient::connect_env()
        .await
        .map_err(|e| Error::new(ErrorKind::Auth, format!("cannot reach the SSH agent: {e}")))?;
    match try_agent(handle, user, agent).await? {
        Some(ok) => Ok(ok),
        None => Err(Error::new(ErrorKind::Auth, "the SSH agent did not list its keys")),
    }
}

#[cfg(windows)]
async fn auth_agent(handle: &mut SshHandle, user: &str) -> Result<bool> {
    const AGENT_TIMEOUT: Duration = Duration::from_secs(5);
    let mut reached = false;
    // 1. The Windows OpenSSH agent service (or whatever SSH_AUTH_SOCK names).
    let pipe = std::env::var("SSH_AUTH_SOCK")
        .ok()
        .filter(|p| p.starts_with(r"\\.\pipe\"))
        .unwrap_or_else(|| r"\\.\pipe\openssh-ssh-agent".to_string());
    if let Ok(Ok(agent)) = tokio::time::timeout(AGENT_TIMEOUT, AgentClient::connect_named_pipe(pipe)).await {
        match try_agent(handle, user, agent).await? {
            Some(true) => return Ok(true),
            Some(false) => reached = true,
            None => {}
        }
    }
    // 2. Pageant (PuTTY's agent).
    if let Ok(Ok(agent)) = tokio::time::timeout(AGENT_TIMEOUT, AgentClient::connect_pageant()).await {
        match try_agent(handle, user, agent).await? {
            Some(true) => return Ok(true),
            Some(false) => reached = true,
            None => {}
        }
    }
    if reached {
        Ok(false)
    } else {
        Err(Error::new(ErrorKind::Auth, "no SSH agent is running (tried the Windows OpenSSH agent and Pageant)"))
    }
}

#[cfg(not(any(unix, windows)))]
async fn auth_agent(_handle: &mut SshHandle, _user: &str) -> Result<bool> {
    Err(Error::unsupported("SSH agent on this platform"))
}

/// What the server offers, detected when the SFTP channel is opened.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Features {
    pub posix_rename: bool,
    pub fsync: bool,
    pub copy_data: bool,
    pub statvfs: bool,
    /// Payload bytes of one read / write request.
    pub read_len: u32,
    pub write_len: u32,
}

/// A live SSH connection with one SFTP channel.
pub(crate) struct Conn {
    pub sftp: RawSftpSession,
    pub feats: Features,
    handle: SshHandle,
    _jumps: Vec<SshHandle>,
    broken: AtomicBool,
    /// Limits simultaneously open handles to what the server allows.
    handles: Arc<Semaphore>,
    /// Smallest request round trip seen, in microseconds (0 = none yet).
    rtt_micros: AtomicU64,
    /// Upload window; shared by all `write_at` calls on this connection.
    pub upload_window: Mutex<Window>,
}

impl Conn {
    pub(crate) async fn open(shared: &Arc<Shared>) -> Result<Conn> {
        let cfg = &shared.cfg;
        let target = known_hosts::host_label(&cfg.host, cfg.port);
        let ssh = connect_ssh(shared, cfg, 0).await?;
        let channel = ssh
            .handle
            .channel_open_session()
            .await
            .map_err(|e| map_ssh(e, &format!("opening a session on {target}")))?;
        channel
            .request_subsystem(true, "sftp")
            .await
            .map_err(|e| map_ssh(e, &format!("requesting the SFTP subsystem on {target}")))?;
        let sftp_cfg = russh_sftp::client::Config {
            max_packet_len: MAX_REPLY_PACKET,
            request_timeout_secs: REQUEST_TIMEOUT_SECS,
            ..Default::default()
        };
        let mut sftp = RawSftpSession::new_with_config(channel.into_stream(), sftp_cfg);
        let started = Instant::now();
        let version = tokio::time::timeout(cfg.connect_timeout, sftp.init())
            .await
            .map_err(|_| {
                Error::new(ErrorKind::Transient, format!("{target} did not start the SFTP subsystem in time"))
            })?
            .map_err(|e| map_sftp(e, &format!("starting SFTP on {target}")))?;
        let rtt = started.elapsed();
        let has = |name: &str, ver: &str| version.extensions.get(name).is_some_and(|v| v == ver);

        let mut read_len = u64::from(DEFAULT_IO_LEN);
        let mut write_len = u64::from(DEFAULT_IO_LEN);
        let mut max_handles = Semaphore::MAX_PERMITS.min(1024);
        // A server that announces the extension but fails the query is treated as not having it.
        if has(extensions::LIMITS, "1")
            && let Ok(reply) = sftp.limits().await
        {
            let limits: Limits = reply.into();
            if let Some(r) = limits.read_len {
                read_len = r;
            }
            if let Some(w) = limits.write_len {
                write_len = w;
            }
            if let Some(p) = limits.packet_len {
                write_len = write_len.min(p.saturating_sub(WRITE_OVERHEAD));
                read_len = read_len.min(p.saturating_sub(WRITE_OVERHEAD));
            }
            if let Some(h) = limits.open_handles {
                max_handles = usize::try_from(h).unwrap_or(max_handles).clamp(1, max_handles);
            }
            sftp.set_limits(limits);
        }
        let clamp_len = |v: u64| u32::try_from(v.clamp(1024, MAX_IO_LEN)).unwrap_or(DEFAULT_IO_LEN);
        let feats = Features {
            posix_rename: has(extensions::POSIX_RENAME, "1"),
            fsync: has(extensions::FSYNC, "1"),
            copy_data: has(COPY_DATA, "1"),
            statvfs: has(extensions::STATVFS, "2"),
            read_len: clamp_len(read_len),
            write_len: clamp_len(write_len),
        };
        Ok(Conn {
            sftp,
            feats,
            handle: ssh.handle,
            _jumps: ssh.jumps,
            broken: AtomicBool::new(false),
            handles: Arc::new(Semaphore::new(max_handles)),
            rtt_micros: AtomicU64::new(u64::try_from(rtt.as_micros()).unwrap_or(u64::MAX).max(1)),
            upload_window: Mutex::new(Window::new(feats.write_len)),
        })
    }

    pub(crate) fn alive(&self) -> bool {
        !self.broken.load(Ordering::Relaxed) && !self.handle.is_closed()
    }

    /// Map an SFTP error, remembering when it means the connection is gone.
    pub(crate) fn fail(&self, e: SftpError, what: &str) -> Error {
        if is_connection_error(&e) {
            self.broken.store(true, Ordering::Relaxed);
        }
        map_sftp(e, what)
    }

    pub(crate) fn rtt(&self) -> Option<Duration> {
        match self.rtt_micros.load(Ordering::Relaxed) {
            0 => None,
            us => Some(Duration::from_micros(us)),
        }
    }

    /// Feed one measured request round trip. The minimum is kept: requests
    /// queued behind bulk data only ever look slower than the path really is.
    pub(crate) fn note_rtt(&self, sample: Duration) {
        let us = u64::try_from(sample.as_micros()).unwrap_or(u64::MAX).max(1);
        self.rtt_micros.fetch_min(us, Ordering::Relaxed);
    }

    pub(crate) fn upload_requests(&self) -> usize {
        lock(&self.upload_window).requests()
    }

    pub(crate) fn upload_progress(&self, bytes: usize) {
        lock(&self.upload_window).on_progress(bytes, self.rtt(), Instant::now());
    }

    pub(crate) async fn shutdown(&self) {
        self.broken.store(true, Ordering::Relaxed);
        let _ = self.sftp.close_session();
        let _ = self.handle.disconnect(russh::Disconnect::ByApplication, "", "en").await;
    }
}

/// An open remote file or directory handle that is closed when dropped.
pub(crate) struct OpenHandle {
    pub conn: Arc<Conn>,
    pub handle: SftpHandle,
    permit: Option<OwnedSemaphorePermit>,
    closed: AtomicBool,
}

impl OpenHandle {
    async fn permit(conn: &Arc<Conn>) -> Result<OwnedSemaphorePermit> {
        conn.handles.clone().acquire_owned().await.map_err(|_| Error::transient("connection is shutting down"))
    }

    pub(crate) async fn open(conn: &Arc<Conn>, path: &str, flags: OpenFlags, what: &str) -> Result<Self> {
        let permit = Self::permit(conn).await?;
        let started = Instant::now();
        let h = conn.sftp.open(path, flags, FileAttributes::empty()).await.map_err(|e| conn.fail(e, what))?;
        conn.note_rtt(started.elapsed());
        Ok(Self { conn: conn.clone(), handle: h.handle, permit: Some(permit), closed: AtomicBool::new(false) })
    }

    pub(crate) async fn opendir(conn: &Arc<Conn>, path: &str, what: &str) -> Result<Self> {
        let permit = Self::permit(conn).await?;
        let h = conn.sftp.opendir(path).await.map_err(|e| conn.fail(e, what))?;
        Ok(Self { conn: conn.clone(), handle: h.handle, permit: Some(permit), closed: AtomicBool::new(false) })
    }

    /// Close and wait for the server's answer (a failed close can mean lost writes).
    pub(crate) async fn close(&self, what: &str) -> Result<()> {
        if self.closed.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        self.conn.sftp.close(self.handle.clone()).await.map(|_| ()).map_err(|e| self.conn.fail(e, what))
    }
}

impl Drop for OpenHandle {
    fn drop(&mut self) {
        if self.closed.swap(true, Ordering::SeqCst) || !self.conn.alive() {
            return;
        }
        // Dropped without `close` (for example a read stream abandoned half way):
        // close in the background so the server-side handle is not leaked.
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let conn = self.conn.clone();
            let handle = self.handle.clone();
            let permit = self.permit.take();
            rt.spawn(async move {
                let _ = conn.sftp.close(handle).await;
                drop(permit);
            });
        }
    }
}
