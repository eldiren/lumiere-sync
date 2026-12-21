//! Control connections: TLS setup, login, feature negotiation, error mapping
//! and the connection pool.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ls_vfs::{Error, ErrorKind, Result};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use suppaftp::tokio::{AsyncRustlsConnector, AsyncRustlsFtpStream, AsyncRustlsStream, TransferStream};
use suppaftp::types::FileType;
use suppaftp::{FtpError, Mode};
use tokio::net::TcpStream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::parse::ServerFeatures;
use crate::{FtpConfig, FtpSecurity};

pub(crate) type Ftp = AsyncRustlsFtpStream;
pub(crate) type Xfer = TransferStream<AsyncRustlsStream>;

/// Longest wait for one reply or one block of data.
pub(crate) const IO_TIMEOUT: Duration = Duration::from_secs(60);
/// A pooled connection idle for longer than this is probed with NOOP first.
const STALE_AFTER: Duration = Duration::from_secs(15);
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

// --- errors ---------------------------------------------------------------------

/// A failed FTP operation, before it is given a meaning for the caller.
#[derive(Debug)]
pub(crate) struct Fail {
    /// Reply code, when the server answered with one we did not want.
    pub code: Option<u32>,
    pub text: String,
    /// Kind for failures without a reply code.
    pub kind: ErrorKind,
    /// The control connection can no longer be trusted to be in sync.
    pub broken: bool,
}

fn one_line(s: &str) -> String {
    let mut out = String::new();
    for w in s.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(w);
        if out.len() > 300 {
            out.push_str("...");
            break;
        }
    }
    out
}

/// Meaning of a reply code. `on_550` decides what a bare "550" means for the
/// operation at hand (missing file on reads, refusal on writes).
pub(crate) fn reply_kind(code: u32, text: &str, on_550: ErrorKind) -> ErrorKind {
    match code {
        // 522: the data connection's TLS session was not accepted; a fresh
        // control connection gets fresh session tickets.
        421 | 425 | 426 | 450 | 451 | 522 => ErrorKind::Transient,
        452 | 552 => ErrorKind::NoSpace,
        332 | 430 | 530 | 532 => ErrorKind::Auth,
        202 | 500 | 501 | 502 | 504 => ErrorKind::Unsupported,
        550 | 553 => {
            let t = text.to_ascii_lowercase();
            let has = |words: &[&str]| words.iter().any(|w| t.contains(w));
            // "Can't check for file existence" is how Pure-FTPd says that there is none.
            if has(&[
                "no such",
                "not found",
                "does not exist",
                "doesn't exist",
                "cannot find",
                "not exist",
                "can't check for file existence",
            ]) {
                ErrorKind::NotFound
            } else if has(&["exist"]) {
                ErrorKind::AlreadyExists
            } else if has(&["permission", "denied", "not allowed", "access", "read-only", "read only"]) {
                ErrorKind::PermissionDenied
            } else if has(&["no space", "quota", "disk full"]) {
                ErrorKind::NoSpace
            } else if code == 553 {
                ErrorKind::InvalidPath
            } else {
                on_550
            }
        }
        400..=499 => ErrorKind::Transient,
        _ => ErrorKind::Other,
    }
}

impl Fail {
    pub fn from_ftp(e: FtpError) -> Self {
        match e {
            FtpError::ConnectionError(io) => {
                let mapped = Error::from(io);
                match mapped.kind {
                    // Refused before anything was sent (e.g. CR/LF in a name).
                    ErrorKind::InvalidPath => {
                        Self { code: None, text: mapped.message, kind: ErrorKind::InvalidPath, broken: false }
                    }
                    ErrorKind::Other | ErrorKind::NotFound | ErrorKind::AlreadyExists | ErrorKind::PermissionDenied => {
                        Self {
                            code: None,
                            text: format!("connection failed: {}", mapped.message),
                            kind: ErrorKind::Transient,
                            broken: true,
                        }
                    }
                    k => Self {
                        code: None,
                        text: format!("connection failed: {}", mapped.message),
                        kind: k,
                        broken: true,
                    },
                }
            }
            FtpError::SecureError(s) => {
                let l = s.to_ascii_lowercase();
                let cert = ["certificate", "cert ", "notvalidforname", "unknownissuer", "invalid peer"]
                    .iter()
                    .any(|w| l.contains(w));
                Self {
                    code: None,
                    text: format!("TLS failed: {}", one_line(&s)),
                    kind: if cert { ErrorKind::Untrusted } else { ErrorKind::Transient },
                    broken: true,
                }
            }
            FtpError::UnexpectedResponse(r) => {
                let code = r.status.code();
                let text = one_line(&String::from_utf8_lossy(&r.body));
                Self { code: Some(code), text, kind: ErrorKind::Other, broken: matches!(code, 421 | 522 | 0) }
            }
            FtpError::BadResponse => Self {
                code: None,
                text: "the server sent a malformed reply".into(),
                kind: ErrorKind::Transient,
                broken: true,
            },
            FtpError::InvalidAddress(e) => Self {
                code: None,
                text: format!("bad data address from server: {e}"),
                kind: ErrorKind::Transient,
                broken: true,
            },
            FtpError::DataConnectionAlreadyOpen => Self {
                code: None,
                text: "connection is busy with another transfer".into(),
                kind: ErrorKind::Transient,
                broken: true,
            },
        }
    }

    pub fn timeout() -> Self {
        Self { code: None, text: "timed out waiting for the server".into(), kind: ErrorKind::Transient, broken: true }
    }

    fn gone() -> Self {
        Self { code: None, text: "connection already released".into(), kind: ErrorKind::Transient, broken: true }
    }

    pub fn is_reply(&self) -> bool {
        self.code.is_some()
    }

    pub fn kind(&self, on_550: ErrorKind) -> ErrorKind {
        match self.code {
            Some(c) => reply_kind(c, &self.text, on_550),
            None => self.kind,
        }
    }

    pub fn into_error(self, on_550: ErrorKind) -> Error {
        let kind = self.kind(on_550);
        match self.code {
            Some(_) => Error::new(kind, format!("server replied: {}", self.text)),
            None => Error::new(kind, self.text),
        }
    }
}

pub(crate) fn io_error(e: std::io::Error, what: &str) -> Error {
    let mut err = Error::from(e);
    if err.kind == ErrorKind::Other {
        err.kind = ErrorKind::Transient;
    }
    err.context(what)
}

// --- TLS --------------------------------------------------------------------------

/// Accepts any certificate (signatures are still checked). Only used when the
/// user set `accept_invalid_certs`.
#[derive(Debug)]
struct AcceptAnyCert(Arc<CryptoProvider>);

impl ServerCertVerifier for AcceptAnyCert {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// Certificate policy shared by every connection of a backend.
///
/// `tls13` is for servers that accept nothing older; see [`Connector::first`].
fn tls_config(accept_invalid_certs: bool, tls13: bool) -> Result<Arc<ClientConfig>> {
    // Name the provider: other crates in the build may enable a second one,
    // and rustls then refuses to pick a default.
    // ring is deprecated upstream in favour of aws-lc-rs (post-quantum key
    // exchange), which needs cmake/NASM to build; the workspace uses ring.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[if tls13 { &rustls::version::TLS13 } else { &rustls::version::TLS12 }])
        .map_err(|e| Error::other(format!("TLS setup failed: {e}")))?;
    let cfg = if accept_invalid_certs {
        builder.dangerous().with_custom_certificate_verifier(Arc::new(AcceptAnyCert(provider))).with_no_client_auth()
    } else {
        let mut roots = RootCertStore::empty();
        let native = rustls_native_certs::load_native_certs();
        roots.add_parsable_certificates(native.certs);
        builder.with_root_certificates(roots).with_no_client_auth()
    };
    Ok(Arc::new(cfg))
}

// --- connecting -------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wire {
    Plain,
    Explicit,
    Implicit,
}

/// Everything decided by the first connection and reused by later ones.
#[derive(Debug, Clone)]
pub(crate) struct Negotiated {
    pub wire: Wire,
    pub feats: ServerFeatures,
    /// Absolute server path of the backend root, without a trailing slash
    /// (empty for `/`).
    pub base: String,
}

pub(crate) struct Connector {
    cfg: FtpConfig,
    tls: Arc<ClientConfig>,
    pub neg: Negotiated,
}

/// TLS connector for one control connection and its data connections.
///
/// Servers that require session reuse (RFC 4217 §10.2; vsftpd, ProFTPD,
/// FileZilla Server, libunftp) only accept a data connection that resumes a
/// session of *its own* control connection, so every control connection gets
/// a private session cache.
fn tls_connector(tls: &Arc<ClientConfig>) -> AsyncRustlsConnector {
    let mut cfg = ClientConfig::clone(tls);
    cfg.resumption = rustls::client::Resumption::in_memory_sessions(8);
    AsyncRustlsConnector::from(tokio_rustls::TlsConnector::from(Arc::new(cfg)))
}

async fn within<T>(limit: Duration, fut: impl Future<Output = suppaftp::FtpResult<T>>) -> std::result::Result<T, Fail> {
    match tokio::time::timeout(limit, fut).await {
        Ok(r) => r.map_err(Fail::from_ftp),
        Err(_) => Err(Fail::timeout()),
    }
}

async fn tcp(cfg: &FtpConfig) -> Result<TcpStream> {
    let target = format!("{}:{}", cfg.host, cfg.port);
    let stream =
        match tokio::time::timeout(cfg.connect_timeout, TcpStream::connect((cfg.host.as_str(), cfg.port))).await {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => return Err(io_error(e, &format!("cannot connect to {target}"))),
            Err(_) => return Err(Error::transient(format!("cannot connect to {target}: timed out"))),
        };
    let _ = stream.set_nodelay(true);
    Ok(stream)
}

/// Open the control connection and bring it to the point where USER can be sent.
async fn open_control(cfg: &FtpConfig, tls: &Arc<ClientConfig>, wire: Wire) -> std::result::Result<Ftp, OpenError> {
    let stream = tcp(cfg).await.map_err(OpenError::Fatal)?;
    let fatal =
        |f: Fail| OpenError::Fatal(f.into_error(ErrorKind::Other).context(format!("connecting to {}", cfg.host)));
    match wire {
        Wire::Plain => within(cfg.connect_timeout, Ftp::connect_with_stream(stream)).await.map_err(fatal),
        Wire::Implicit => {
            within(cfg.connect_timeout, Ftp::connect_secure_implicit_with_stream(stream, tls_connector(tls), &cfg.host))
                .await
                .map_err(fatal)
        }
        Wire::Explicit => {
            let ftp = within(cfg.connect_timeout, Ftp::connect_with_stream(stream)).await.map_err(fatal)?;
            match within(cfg.connect_timeout, ftp.into_secure(tls_connector(tls), &cfg.host)).await {
                Ok(f) => Ok(f),
                // The server answered AUTH TLS with a refusal: it has no TLS.
                Err(f) if f.is_reply() && !f.broken => Err(OpenError::NoTls(f.text)),
                Err(f) => Err(fatal(f)),
            }
        }
    }
}

/// The server ended the TLS handshake over the version or ciphers on offer.
fn wants_other_tls(e: &Error) -> bool {
    let text = e.to_string().to_lowercase().replace([' ', '_'], "");
    text.contains("alert") && ["protocolversion", "handshakefailure"].iter().any(|a| text.contains(a))
}

enum OpenError {
    /// The server refused `AUTH TLS`.
    NoTls(String),
    Fatal(Error),
}

async fn login(ftp: &mut Ftp, cfg: &FtpConfig) -> Result<()> {
    let (user, pass) =
        if cfg.user.is_empty() { ("anonymous", "anonymous@") } else { (cfg.user.as_str(), cfg.password.as_str()) };
    within(cfg.connect_timeout, ftp.login(user, pass)).await.map_err(|f| {
        let kind = match f.code {
            Some(c) if (500..600).contains(&c) || c == 430 || c == 332 => ErrorKind::Auth,
            _ => f.kind(ErrorKind::Auth),
        };
        // Only the server's reply is quoted; the password never is.
        Error::new(kind, format!("login as '{user}' failed: {}", f.text))
    })
}

fn normalize_base(root: &str, pwd: Option<&str>) -> String {
    let joined = if root.starts_with('/') { root.to_string() } else { format!("{}/{}", pwd.unwrap_or("/"), root) };
    let mut out = String::new();
    for comp in joined.split('/').filter(|c| !c.is_empty() && *c != ".") {
        out.push('/');
        out.push_str(comp);
    }
    out
}

/// Per-connection settings after login.
async fn configure(mut ftp: Ftp, cfg: &FtpConfig, wire: Wire, feats: &ServerFeatures) -> Result<Ftp> {
    let soft = |r: std::result::Result<(), Fail>| match r {
        // A refusal of an optional setting is not a reason to give up.
        Err(f) if !f.is_reply() || f.broken => Err(f.into_error(ErrorKind::Other)),
        _ => Ok(()),
    };
    if wire == Wire::Implicit {
        // Nothing but PROT P turns on TLS for the data connections (RFC 4217 §9), and the library
        // sends it for explicit TLS only. A server that refuses the command encrypts them anyway.
        for cmd in ["PBSZ 0", "PROT P"] {
            soft(within(IO_TIMEOUT, ftp.custom_command(cmd, &[suppaftp::Status::CommandOk])).await.map(|_| ()))?;
        }
    }
    if feats.utf8 {
        soft(within(IO_TIMEOUT, ftp.opts("UTF8", Some("ON"))).await)?;
    }
    if let Some(facts) = feats.mlst_opts() {
        soft(within(IO_TIMEOUT, ftp.opts("MLST", Some(facts))).await)?;
    }
    within(IO_TIMEOUT, ftp.transfer_type(FileType::Binary))
        .await
        .map_err(|f| f.into_error(ErrorKind::Other).context("selecting binary mode"))?;
    if cfg.passive {
        ftp.set_mode(if feats.epsv { Mode::ExtendedPassive } else { Mode::Passive });
        // Connect data sockets to the host we already talk to, whatever
        // address PASV claims (NAT, and no bouncing to third parties).
        ftp.set_passive_nat_workaround(true);
    } else {
        ftp = ftp.active_mode(IO_TIMEOUT);
    }
    Ok(ftp)
}

impl Connector {
    /// Make the first connection: settle TLS, log in, read FEAT, find the root.
    pub async fn first(cfg: FtpConfig, ignore_features: &[&str]) -> Result<(Self, Ftp)> {
        // Many servers only accept a data connection that resumes the TLS session of the control
        // connection. A TLS 1.2 session can be resumed any number of times. A TLS 1.3 ticket works
        // once, and an upload brings no new one, so after a few uploads such a server would refuse.
        match Self::first_with(cfg.clone(), ignore_features, false).await {
            Err(e) if cfg.security != FtpSecurity::Plain && wants_other_tls(&e) => {
                Self::first_with(cfg, ignore_features, true).await
            }
            other => other,
        }
    }

    async fn first_with(cfg: FtpConfig, ignore_features: &[&str], tls13: bool) -> Result<(Self, Ftp)> {
        let tls = tls_config(cfg.accept_invalid_certs, tls13)?;
        let (ftp, wire) = match cfg.security {
            FtpSecurity::Plain => (open_control(&cfg, &tls, Wire::Plain).await, Wire::Plain),
            FtpSecurity::ImplicitTls => (open_control(&cfg, &tls, Wire::Implicit).await, Wire::Implicit),
            FtpSecurity::ExplicitTls => match open_control(&cfg, &tls, Wire::Explicit).await {
                Err(OpenError::NoTls(_)) if cfg.allow_plain_fallback => {
                    (open_control(&cfg, &tls, Wire::Plain).await, Wire::Plain)
                }
                other => (other, Wire::Explicit),
            },
        };
        let mut ftp = match ftp {
            Ok(f) => f,
            Err(OpenError::Fatal(e)) => return Err(e),
            Err(OpenError::NoTls(reply)) => {
                return Err(Error::new(
                    ErrorKind::Untrusted,
                    format!(
                        "{} does not offer TLS (server replied: {reply}) and unencrypted FTP is not allowed for this connection",
                        cfg.host
                    ),
                ));
            }
        };
        login(&mut ftp, &cfg).await?;
        let feats = match within(IO_TIMEOUT, ftp.feat()).await {
            Ok(map) => ServerFeatures::from_map(&map, ignore_features),
            // No FEAT at all: an old server; use the baseline.
            Err(f) if f.is_reply() && !f.broken => ServerFeatures::default(),
            Err(f) => return Err(f.into_error(ErrorKind::Other).context("reading server features")),
        };
        let base = if cfg.root.starts_with('/') {
            normalize_base(&cfg.root, None)
        } else {
            let pwd = within(IO_TIMEOUT, ftp.pwd()).await.ok();
            normalize_base(&cfg.root, pwd.as_deref())
        };
        let ftp = configure(ftp, &cfg, wire, &feats).await?;
        Ok((Self { cfg, tls, neg: Negotiated { wire, feats, base } }, ftp))
    }

    /// Open another connection the same way the first one ended up.
    async fn another(&self) -> Result<Ftp> {
        let mut ftp = match open_control(&self.cfg, &self.tls, self.neg.wire).await {
            Ok(f) => f,
            Err(OpenError::Fatal(e)) => return Err(e),
            // TLS worked before; never drop to plain text behind the user's back.
            Err(OpenError::NoTls(reply)) => {
                return Err(Error::new(
                    ErrorKind::Untrusted,
                    format!("{} stopped offering TLS (server replied: {reply})", self.cfg.host),
                ));
            }
        };
        login(&mut ftp, &self.cfg).await?;
        configure(ftp, &self.cfg, self.neg.wire, &self.neg.feats).await
    }
}

// --- pool ---------------------------------------------------------------------------

pub(crate) struct PoolShared {
    sem: Arc<Semaphore>,
    idle: Mutex<Vec<(Ftp, Instant)>>,
    connector: Connector,
    /// Control connections opened so far, including the first.
    opened: AtomicUsize,
}

#[derive(Clone)]
pub(crate) struct Pool {
    shared: Arc<PoolShared>,
}

/// A checked-out connection. Returned to the pool on drop unless it was
/// marked broken or dropped in the middle of an operation.
pub(crate) struct Lease {
    pub(crate) ftp: Option<Ftp>,
    shared: Arc<PoolShared>,
    _permit: OwnedSemaphorePermit,
    /// Out of sync or dead: close instead of reusing.
    pub(crate) broken: bool,
    /// A command or transfer is in flight.
    pub(crate) busy: bool,
}

impl Lease {
    pub fn settle<T>(&mut self, r: std::result::Result<T, Fail>) -> std::result::Result<T, Fail> {
        self.busy = false;
        if let Err(f) = &r
            && f.broken
        {
            self.broken = true;
        }
        r
    }

    pub fn gone<T>() -> std::result::Result<T, Fail> {
        Err(Fail::gone())
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if let Some(ftp) = self.ftp.take()
            && !self.broken
            && !self.busy
        {
            let mut idle = self.shared.idle.lock().unwrap_or_else(|e| e.into_inner());
            idle.push((ftp, Instant::now()));
        }
        // Otherwise the socket closes here; the pool opens a fresh one on demand.
    }
}

/// Run one control-connection call on a lease with a timeout, tracking
/// whether the connection stays usable. Yields `Result<T, Fail>`.
macro_rules! op {
    ($lease:expr, |$ftp:ident| $e:expr) => {{
        let l: &mut $crate::conn::Lease = &mut $lease;
        l.busy = true;
        let r = match l.ftp.as_mut() {
            Some($ftp) => match tokio::time::timeout($crate::conn::IO_TIMEOUT, $e).await {
                Ok(r) => r.map_err($crate::conn::Fail::from_ftp),
                Err(_) => Err($crate::conn::Fail::timeout()),
            },
            None => $crate::conn::Lease::gone(),
        };
        l.settle(r)
    }};
}
pub(crate) use op;

impl Pool {
    pub fn new(connector: Connector, first: Ftp, size: usize) -> Self {
        let size = size.max(1);
        let shared = Arc::new(PoolShared {
            sem: Arc::new(Semaphore::new(size)),
            idle: Mutex::new(vec![(first, Instant::now())]),
            connector,
            opened: AtomicUsize::new(1),
        });
        Self { shared }
    }

    fn pop_idle(&self) -> Option<(Ftp, Instant)> {
        self.shared.idle.lock().unwrap_or_else(|e| e.into_inner()).pop()
    }

    /// Check out a logged-in connection, waiting while all are in use.
    pub async fn get(&self) -> Result<Lease> {
        let permit =
            self.shared.sem.clone().acquire_owned().await.map_err(|_| Error::other("connection pool is closed"))?;
        let mut lease = Lease { ftp: None, shared: self.shared.clone(), _permit: permit, broken: false, busy: false };
        while let Some((mut ftp, since)) = self.pop_idle() {
            // An idle control connection has nothing to say. If the socket is
            // readable, the server hung up or sent a "421 timeout": replace it.
            let quiet = {
                let sock = ftp.get_ref().await;
                matches!(sock.try_read(&mut [0u8; 1]), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock)
            };
            if !quiet {
                continue;
            }
            // A connection can also die silently (NAT, firewall): after a
            // longer pause, ask before trusting it.
            if since.elapsed() < STALE_AFTER
                || matches!(tokio::time::timeout(PROBE_TIMEOUT, ftp.noop()).await, Ok(Ok(())))
            {
                lease.ftp = Some(ftp);
                return Ok(lease);
            }
        }
        lease.ftp = Some(self.shared.connector.another().await?);
        self.shared.opened.fetch_add(1, Ordering::Relaxed);
        Ok(lease)
    }

    pub fn opened(&self) -> usize {
        self.shared.opened.load(Ordering::Relaxed)
    }

    /// Say goodbye on every idle connection.
    pub async fn close_idle(&self) {
        while let Some((mut ftp, _)) = self.pop_idle() {
            let _ = tokio::time::timeout(Duration::from_secs(3), ftp.quit()).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reply_codes_map_to_kinds() {
        use ErrorKind::*;
        assert_eq!(reply_kind(550, "550 File not found", PermissionDenied), NotFound);
        assert_eq!(reply_kind(550, "550 No such file or directory", PermissionDenied), NotFound);
        assert_eq!(reply_kind(550, "550 Permission denied", NotFound), PermissionDenied);
        assert_eq!(reply_kind(550, "550 Permision denied", NotFound), PermissionDenied);
        assert_eq!(reply_kind(550, "550 File already exists", NotFound), AlreadyExists);
        assert_eq!(reply_kind(550, "550 Can't check for file existence", PermissionDenied), NotFound);
        assert_eq!(reply_kind(550, "550 Requested action not taken", NotFound), NotFound);
        assert_eq!(reply_kind(550, "550 Requested action not taken", PermissionDenied), PermissionDenied);
        assert_eq!(reply_kind(553, "553 File name not allowed", NotFound), PermissionDenied);
        assert_eq!(reply_kind(553, "553 Bad name", NotFound), InvalidPath);
        assert_eq!(reply_kind(530, "530 Login incorrect", NotFound), Auth);
        for c in [421, 425, 426, 450, 451, 499] {
            assert_eq!(reply_kind(c, "", NotFound), Transient, "{c}");
        }
        assert_eq!(reply_kind(452, "", NotFound), NoSpace);
        assert_eq!(reply_kind(552, "", NotFound), NoSpace);
        assert_eq!(reply_kind(502, "", NotFound), Unsupported);
        assert_eq!(reply_kind(551, "", NotFound), Other);
    }

    #[test]
    fn connection_failures_are_transient_and_break_the_connection() {
        let f = Fail::from_ftp(FtpError::ConnectionError(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "reset",
        )));
        assert!(f.broken && !f.is_reply());
        assert_eq!(f.into_error(ErrorKind::NotFound).kind, ErrorKind::Transient);
        let f = Fail::from_ftp(FtpError::BadResponse);
        assert!(f.broken);
        assert_eq!(Fail::timeout().into_error(ErrorKind::NotFound).kind, ErrorKind::Transient);
        let f = Fail::from_ftp(FtpError::SecureError("invalid peer certificate: UnknownIssuer".into()));
        assert_eq!(f.into_error(ErrorKind::Other).kind, ErrorKind::Untrusted);
    }

    #[test]
    fn base_paths() {
        assert_eq!(normalize_base("", Some("/home/u")), "/home/u");
        assert_eq!(normalize_base("", Some("/")), "");
        assert_eq!(normalize_base("/", Some("/home/u")), "");
        assert_eq!(normalize_base("/srv//data/", None), "/srv/data");
        assert_eq!(normalize_base("sub", Some("/home/u/")), "/home/u/sub");
        assert_eq!(normalize_base("sub", None), "/sub");
    }
}
