//! In-process SSH + SFTP server for the integration tests. It serves a
//! temporary folder and offers the OpenSSH extensions the backend uses
//! (`limits`, `posix-rename`, `fsync`) plus `copy-data`, each switchable so
//! the fallback paths can be tested too.

#![allow(dead_code)]

use russh::keys::ssh_key::{self, PublicKey};
use russh::keys::{Algorithm, PrivateKey};
use russh::server::{Auth, ChannelOpenHandle, Msg, Response, Session, VerifiedPublicKey};
use russh::{Channel, ChannelId};
use russh_sftp::protocol::{
    Attrs, Data, ExtendedReply, File, FileAttributes, Handle, Name, OpenFlags, Packet, SftpHandle, SftpString, Status,
    StatusCode, Version,
};
use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

pub const USER: &str = "tester";
pub const PASSWORD: &str = "correct horse battery staple";
pub const KBD_CODE: &str = "424242";
pub const KBD_PROMPT: &str = "Code: ";

/// Values announced through `limits@openssh.com` (those of OpenSSH itself).
pub const MAX_PACKET: u64 = 256 * 1024;
pub const MAX_RW: u64 = 255 * 1024;
pub const MAX_HANDLES: u64 = 64;

#[derive(Clone)]
pub struct ServerOptions {
    pub limits: bool,
    pub posix_rename: bool,
    pub fsync: bool,
    pub copy_data: bool,
    /// Answer reads with at most this many bytes (a legal "short read").
    pub short_reads: Option<u32>,
    pub authorized_key: Option<PublicKey>,
    pub host_key: Option<PrivateKey>,
    /// The folder the server starts in, such as `/home/me`.
    pub home: String,
}

impl Default for ServerOptions {
    fn default() -> Self {
        Self {
            limits: true,
            posix_rename: true,
            fsync: true,
            copy_data: true,
            short_reads: None,
            authorized_key: None,
            host_key: None,
            home: "/".into(),
        }
    }
}

#[derive(Default)]
pub struct Stats {
    /// SFTP sessions started (one per SSH connection of the backend).
    pub sessions: AtomicUsize,
    pub limits_queries: AtomicU64,
    pub posix_renames: AtomicU64,
    pub plain_renames: AtomicU64,
    pub fsyncs: AtomicU64,
    pub copies: AtomicU64,
    pub tunnels: AtomicU64,
    pub largest_write: AtomicU64,
    pub largest_read_request: AtomicU64,
    pub open_handles: AtomicUsize,
    pub peak_handles: AtomicUsize,
    /// Bytes written / read per SFTP session, to see how work was spread.
    pub written: Mutex<HashMap<usize, u64>>,
    pub read: Mutex<HashMap<usize, u64>>,
}

impl Stats {
    pub fn sessions_that_wrote(&self) -> usize {
        self.written.lock().unwrap().values().filter(|b| **b > 0).count()
    }
    pub fn sessions_that_read(&self) -> usize {
        self.read.lock().unwrap().values().filter(|b| **b > 0).count()
    }
}

struct Shared {
    root: PathBuf,
    opts: ServerOptions,
    stats: Arc<Stats>,
    connections: Mutex<Vec<tokio::task::AbortHandle>>,
}

pub struct TestServer {
    pub port: u16,
    pub host_key: PrivateKey,
    pub stats: Arc<Stats>,
    root: tempfile::TempDir,
    shared: Arc<Shared>,
    accept: tokio::task::JoinHandle<()>,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.accept.abort();
        self.drop_connections();
    }
}

pub fn new_key() -> PrivateKey {
    PrivateKey::random(&mut russh::keys::key::safe_rng(), Algorithm::Ed25519).unwrap()
}

impl TestServer {
    pub async fn start(opts: ServerOptions) -> Self {
        Self::start_on(opts, 0).await
    }

    /// `port` 0 picks a free one.
    pub async fn start_on(opts: ServerOptions, port: u16) -> Self {
        let root = tempfile::tempdir().unwrap();
        let host_key = opts.host_key.clone().unwrap_or_else(new_key);
        let stats = Arc::new(Stats::default());
        let shared = Arc::new(Shared {
            root: root.path().to_path_buf(),
            opts,
            stats: stats.clone(),
            connections: Mutex::new(Vec::new()),
        });
        let config = Arc::new(russh::server::Config {
            auth_rejection_time: Duration::from_millis(10),
            auth_rejection_time_initial: Some(Duration::ZERO),
            keys: vec![host_key.clone()],
            window_size: 16 << 20,
            nodelay: true,
            ..Default::default()
        });
        let listener = TcpListener::bind(("127.0.0.1", port)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let sh = shared.clone();
        let accept = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let _ = socket.set_nodelay(true);
                let handler = SshSession { shared: sh.clone(), channels: HashMap::new() };
                let config = config.clone();
                // Own task per connection: aborting it drops the socket without a goodbye.
                let task = tokio::spawn(async move {
                    if let Ok((_handle, session)) = russh::server::start_stream(config, socket, handler).await {
                        let _ = session.await;
                    }
                });
                sh.connections.lock().unwrap().push(task.abort_handle());
            }
        });
        Self { port, host_key, stats, root, shared, accept }
    }

    pub fn root(&self) -> &Path {
        self.root.path()
    }

    pub fn public_key(&self) -> PublicKey {
        self.host_key.public_key().clone()
    }

    /// Kill every live connection abruptly; the listener keeps accepting.
    pub fn drop_connections(&self) {
        for c in self.shared.connections.lock().unwrap().drain(..) {
            c.abort();
        }
    }
}

// ------------------------------------------------------------------- SSH

struct SshSession {
    shared: Arc<Shared>,
    channels: HashMap<ChannelId, Channel<Msg>>,
}

impl russh::server::Handler for SshSession {
    type Error = russh::Error;

    async fn auth_password(&mut self, user: &str, password: &str) -> Result<Auth, Self::Error> {
        Ok(if user == USER && password == PASSWORD { Auth::Accept } else { Auth::reject() })
    }

    async fn auth_publickey(&mut self, user: &str, key: VerifiedPublicKey<'_>) -> Result<Auth, Self::Error> {
        let ok = user == USER
            && self.shared.opts.authorized_key.as_ref().is_some_and(|k| k.key_data() == key.public_key.key_data());
        Ok(if ok { Auth::Accept } else { Auth::reject() })
    }

    async fn auth_keyboard_interactive<'a>(
        &'a mut self,
        user: &str,
        _submethods: &str,
        response: Option<Response<'a>>,
    ) -> Result<Auth, Self::Error> {
        match response {
            None => Ok(Auth::Partial {
                name: Cow::Borrowed("Two-step login"),
                instructions: Cow::Borrowed(""),
                prompts: Cow::Borrowed(&[(Cow::Borrowed(KBD_PROMPT), false)]),
            }),
            Some(mut answers) => {
                let ok = user == USER && answers.next().is_some_and(|a| a.as_ref() == KBD_CODE.as_bytes());
                Ok(if ok { Auth::Accept } else { Auth::reject() })
            }
        }
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.channels.insert(channel.id(), channel);
        reply.accept().await;
        Ok(())
    }

    /// ProxyJump: connect onwards and shovel bytes both ways.
    async fn channel_open_direct_tcpip(
        &mut self,
        channel: Channel<Msg>,
        host_to_connect: &str,
        port_to_connect: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        let Ok(mut onward) = TcpStream::connect((host_to_connect, port_to_connect as u16)).await else {
            return Ok(());
        };
        let _ = onward.set_nodelay(true);
        self.shared.stats.tunnels.fetch_add(1, Ordering::Relaxed);
        reply.accept().await;
        tokio::spawn(async move {
            let mut stream = channel.into_stream();
            let _ = tokio::io::copy_bidirectional(&mut stream, &mut onward).await;
        });
        Ok(())
    }

    async fn subsystem_request(
        &mut self,
        channel_id: ChannelId,
        name: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        match (name, self.channels.remove(&channel_id)) {
            ("sftp", Some(channel)) => {
                session.channel_success(channel_id)?;
                let no = self.shared.stats.sessions.fetch_add(1, Ordering::Relaxed);
                let handler = Sftp { shared: self.shared.clone(), session_no: no, handles: HashMap::new(), next: 0 };
                let config = russh_sftp::server::Config { max_client_packet_len: MAX_PACKET as u32 };
                russh_sftp::server::run_with_config(channel.into_stream(), handler, config).await;
            }
            _ => session.channel_failure(channel_id)?,
        }
        Ok(())
    }
}

// ------------------------------------------------------------------ SFTP

enum Open {
    File(std::fs::File),
    Dir(Vec<File>),
}

struct Sftp {
    shared: Arc<Shared>,
    session_no: usize,
    handles: HashMap<Vec<u8>, Open>,
    next: u64,
}

fn ok(id: u32) -> Status {
    Status { id, status_code: StatusCode::Ok, error_message: "Ok".into(), language_tag: "en-US".into() }
}

fn io_status(e: std::io::Error) -> StatusCode {
    match e.kind() {
        std::io::ErrorKind::NotFound => StatusCode::NoSuchFile,
        std::io::ErrorKind::PermissionDenied => StatusCode::PermissionDenied,
        _ => StatusCode::Failure,
    }
}

fn read_at(file: &std::fs::File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    #[cfg(unix)]
    {
        std::os::unix::fs::FileExt::read_at(file, buf, offset)
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::FileExt::seek_read(file, buf, offset)
    }
}

fn write_at(file: &std::fs::File, mut buf: &[u8], mut offset: u64) -> std::io::Result<()> {
    while !buf.is_empty() {
        #[cfg(unix)]
        let n = std::os::unix::fs::FileExt::write_at(file, buf, offset)?;
        #[cfg(windows)]
        let n = std::os::windows::fs::FileExt::seek_write(file, buf, offset)?;
        buf = &buf[n..];
        offset += n as u64;
    }
    Ok(())
}

/// Reader for the big-endian fields of an extended request.
struct Fields<'a>(&'a [u8]);

impl<'a> Fields<'a> {
    fn string(&mut self) -> Result<&'a [u8], StatusCode> {
        let len = self.u32()? as usize;
        if self.0.len() < len {
            return Err(StatusCode::BadMessage);
        }
        let (s, rest) = self.0.split_at(len);
        self.0 = rest;
        Ok(s)
    }
    fn u32(&mut self) -> Result<u32, StatusCode> {
        let (head, rest) = self.0.split_first_chunk::<4>().ok_or(StatusCode::BadMessage)?;
        self.0 = rest;
        Ok(u32::from_be_bytes(*head))
    }
    fn u64(&mut self) -> Result<u64, StatusCode> {
        let (head, rest) = self.0.split_first_chunk::<8>().ok_or(StatusCode::BadMessage)?;
        self.0 = rest;
        Ok(u64::from_be_bytes(*head))
    }
}

impl Sftp {
    /// Map an SFTP path (absolute, `/` = served folder) onto the temp folder.
    fn local(&self, path: &SftpString) -> Result<PathBuf, StatusCode> {
        let text = path.to_str().map_err(|_| StatusCode::NoSuchFile)?;
        let mut out = self.shared.root.clone();
        for comp in text.split('/') {
            match comp {
                "" | "." => {}
                ".." => return Err(StatusCode::PermissionDenied),
                c => out.push(c),
            }
        }
        Ok(out)
    }

    fn virtual_path(text: &str) -> String {
        let parts: Vec<&str> = text.split('/').filter(|c| !c.is_empty() && *c != ".").collect();
        format!("/{}", parts.join("/"))
    }

    fn add(&mut self, open: Open) -> SftpHandle {
        self.next += 1;
        let key = format!("h{}", self.next).into_bytes();
        self.handles.insert(key.clone(), open);
        let stats = &self.shared.stats;
        let now = stats.open_handles.fetch_add(1, Ordering::SeqCst) + 1;
        stats.peak_handles.fetch_max(now, Ordering::SeqCst);
        key.into()
    }

    fn file(&self, handle: &SftpHandle) -> Result<&std::fs::File, StatusCode> {
        match self.handles.get(handle.as_bytes()) {
            Some(Open::File(f)) => Ok(f),
            _ => Err(StatusCode::Failure),
        }
    }

    fn set_times(path: &Path, attrs: &FileAttributes) -> Result<(), StatusCode> {
        if let Some(m) = attrs.mtime {
            let file = std::fs::OpenOptions::new().write(true).open(path).map_err(io_status)?;
            let when = std::time::UNIX_EPOCH + Duration::from_secs(u64::from(m));
            file.set_modified(when).map_err(io_status)?;
        }
        Ok(())
    }
}

impl russh_sftp::server::Handler for Sftp {
    type Error = StatusCode;

    fn unimplemented(&self) -> Self::Error {
        StatusCode::OpUnsupported
    }

    async fn init(&mut self, _version: u32, _extensions: HashMap<String, String>) -> Result<Version, Self::Error> {
        let o = &self.shared.opts;
        let mut v = Version::new();
        for (on, name) in [
            (o.limits, "limits@openssh.com"),
            (o.posix_rename, "posix-rename@openssh.com"),
            (o.fsync, "fsync@openssh.com"),
            (o.copy_data, "copy-data"),
        ] {
            if on {
                v.extensions.insert(name.to_string(), "1".to_string());
            }
        }
        Ok(v)
    }

    async fn open(
        &mut self,
        id: u32,
        filename: SftpString,
        pflags: OpenFlags,
        _attrs: FileAttributes,
    ) -> Result<Handle, Self::Error> {
        if self.shared.opts.limits && self.handles.len() as u64 >= MAX_HANDLES {
            return Err(StatusCode::Failure);
        }
        let path = self.local(&filename)?;
        if path.is_dir() {
            return Err(StatusCode::Failure);
        }
        let file = std::fs::OpenOptions::from(pflags).open(&path).map_err(io_status)?;
        Ok(Handle { id, handle: self.add(Open::File(file)) })
    }

    async fn close(&mut self, id: u32, handle: SftpHandle) -> Result<Status, Self::Error> {
        match self.handles.remove(handle.as_bytes()) {
            Some(_) => {
                self.shared.stats.open_handles.fetch_sub(1, Ordering::SeqCst);
                Ok(ok(id))
            }
            None => Err(StatusCode::Failure),
        }
    }

    async fn read(&mut self, id: u32, handle: SftpHandle, offset: u64, len: u32) -> Result<Data, Self::Error> {
        let stats = &self.shared.stats;
        stats.largest_read_request.fetch_max(u64::from(len), Ordering::Relaxed);
        if self.shared.opts.limits && u64::from(len) > MAX_RW {
            return Err(StatusCode::BadMessage);
        }
        let want = len.min(self.shared.opts.short_reads.unwrap_or(u32::MAX)) as usize;
        let file = self.file(&handle)?;
        let mut buf = vec![0u8; want];
        let mut got = 0;
        while got < want {
            match read_at(file, &mut buf[got..], offset + got as u64).map_err(io_status)? {
                0 => break,
                n => got += n,
            }
        }
        if got == 0 {
            return Err(StatusCode::Eof);
        }
        buf.truncate(got);
        *stats.read.lock().unwrap().entry(self.session_no).or_default() += got as u64;
        Ok(Data { id, data: buf })
    }

    async fn write(&mut self, id: u32, handle: SftpHandle, offset: u64, data: Vec<u8>) -> Result<Status, Self::Error> {
        let stats = &self.shared.stats;
        stats.largest_write.fetch_max(data.len() as u64, Ordering::Relaxed);
        if self.shared.opts.limits && data.len() as u64 > MAX_RW {
            return Err(StatusCode::BadMessage);
        }
        write_at(self.file(&handle)?, &data, offset).map_err(io_status)?;
        *stats.written.lock().unwrap().entry(self.session_no).or_default() += data.len() as u64;
        Ok(ok(id))
    }

    async fn lstat(&mut self, id: u32, path: SftpString) -> Result<Attrs, Self::Error> {
        let meta = std::fs::symlink_metadata(self.local(&path)?).map_err(io_status)?;
        Ok(Attrs { id, attrs: FileAttributes::from(&meta) })
    }

    async fn stat(&mut self, id: u32, path: SftpString) -> Result<Attrs, Self::Error> {
        let meta = std::fs::metadata(self.local(&path)?).map_err(io_status)?;
        Ok(Attrs { id, attrs: FileAttributes::from(&meta) })
    }

    async fn fstat(&mut self, id: u32, handle: SftpHandle) -> Result<Attrs, Self::Error> {
        let meta = self.file(&handle)?.metadata().map_err(io_status)?;
        Ok(Attrs { id, attrs: FileAttributes::from(&meta) })
    }

    async fn setstat(&mut self, id: u32, path: SftpString, attrs: FileAttributes) -> Result<Status, Self::Error> {
        Self::set_times(&self.local(&path)?, &attrs)?;
        Ok(ok(id))
    }

    async fn opendir(&mut self, id: u32, path: SftpString) -> Result<Handle, Self::Error> {
        let dir = self.local(&path)?;
        let mut files = vec![File::new(".", FileAttributes::dummy()), File::new("..", FileAttributes::dummy())];
        for entry in std::fs::read_dir(&dir).map_err(io_status)? {
            let entry = entry.map_err(io_status)?;
            let meta = std::fs::symlink_metadata(entry.path()).map_err(io_status)?;
            files.push(File::new(entry.file_name().to_string_lossy().as_ref(), FileAttributes::from(&meta)));
        }
        Ok(Handle { id, handle: self.add(Open::Dir(files)) })
    }

    async fn readdir(&mut self, id: u32, handle: SftpHandle) -> Result<Name, Self::Error> {
        match self.handles.get_mut(handle.as_bytes()) {
            Some(Open::Dir(files)) if !files.is_empty() => {
                // Pages of 100, so listings larger than one reply are exercised.
                let rest = files.split_off(files.len().min(100));
                let page = std::mem::replace(files, rest);
                Ok(Name { id, files: page })
            }
            Some(Open::Dir(_)) => Err(StatusCode::Eof),
            _ => Err(StatusCode::Failure),
        }
    }

    async fn remove(&mut self, id: u32, filename: SftpString) -> Result<Status, Self::Error> {
        std::fs::remove_file(self.local(&filename)?).map_err(io_status)?;
        Ok(ok(id))
    }

    async fn mkdir(&mut self, id: u32, path: SftpString, _attrs: FileAttributes) -> Result<Status, Self::Error> {
        std::fs::create_dir(self.local(&path)?).map_err(io_status)?;
        Ok(ok(id))
    }

    async fn rmdir(&mut self, id: u32, path: SftpString) -> Result<Status, Self::Error> {
        std::fs::remove_dir(self.local(&path)?).map_err(io_status)?;
        Ok(ok(id))
    }

    async fn realpath(&mut self, id: u32, path: SftpString) -> Result<Name, Self::Error> {
        let text = path.to_str().map_err(|_| StatusCode::NoSuchFile)?;
        // A relative path starts in the home folder, as with OpenSSH.
        let text = if text.starts_with('/') { text.to_string() } else { format!("{}/{text}", self.shared.opts.home) };
        Ok(Name { id, files: vec![File::dummy(Self::virtual_path(&text).as_str())] })
    }

    /// Like OpenSSH: plain rename refuses an existing target.
    async fn rename(&mut self, id: u32, oldpath: SftpString, newpath: SftpString) -> Result<Status, Self::Error> {
        let (from, to) = (self.local(&oldpath)?, self.local(&newpath)?);
        if std::fs::symlink_metadata(&to).is_ok() {
            return Err(StatusCode::Failure);
        }
        std::fs::rename(from, to).map_err(io_status)?;
        self.shared.stats.plain_renames.fetch_add(1, Ordering::Relaxed);
        Ok(ok(id))
    }

    async fn readlink(&mut self, id: u32, path: SftpString) -> Result<Name, Self::Error> {
        let target = std::fs::read_link(self.local(&path)?).map_err(io_status)?;
        Ok(Name { id, files: vec![File::dummy(target.to_string_lossy().as_ref())] })
    }

    async fn extended(&mut self, id: u32, request: String, data: Vec<u8>) -> Result<Packet, Self::Error> {
        let o = self.shared.opts.clone();
        let stats = self.shared.stats.clone();
        let mut f = Fields(&data);
        match request.as_str() {
            "limits@openssh.com" if o.limits => {
                stats.limits_queries.fetch_add(1, Ordering::Relaxed);
                let mut reply = Vec::with_capacity(32);
                for v in [MAX_PACKET, MAX_RW, MAX_RW, MAX_HANDLES] {
                    reply.extend_from_slice(&v.to_be_bytes());
                }
                Ok(Packet::ExtendedReply(ExtendedReply { id, data: reply }))
            }
            "posix-rename@openssh.com" if o.posix_rename => {
                let from = self.local(&SftpString::from(f.string()?))?;
                let to = self.local(&SftpString::from(f.string()?))?;
                std::fs::rename(from, to).map_err(io_status)?;
                stats.posix_renames.fetch_add(1, Ordering::Relaxed);
                Ok(ok(id).into())
            }
            "fsync@openssh.com" if o.fsync => {
                let handle = SftpHandle::from(f.string()?);
                self.file(&handle)?.sync_all().map_err(io_status)?;
                stats.fsyncs.fetch_add(1, Ordering::Relaxed);
                Ok(ok(id).into())
            }
            "copy-data" if o.copy_data => {
                let from = SftpHandle::from(f.string()?);
                let (from_offset, length) = (f.u64()?, f.u64()?);
                let to = SftpHandle::from(f.string()?);
                let to_offset = f.u64()?;
                let (src, dst) = (self.file(&from)?, self.file(&to)?);
                let mut buf = vec![0u8; 256 * 1024];
                let mut done = 0u64;
                loop {
                    let want = if length == 0 { buf.len() } else { ((length - done) as usize).min(buf.len()) };
                    if want == 0 {
                        break;
                    }
                    let n = read_at(src, &mut buf[..want], from_offset + done).map_err(io_status)?;
                    if n == 0 {
                        break;
                    }
                    write_at(dst, &buf[..n], to_offset + done).map_err(io_status)?;
                    done += n as u64;
                }
                stats.copies.fetch_add(1, Ordering::Relaxed);
                Ok(ok(id).into())
            }
            _ => Err(StatusCode::OpUnsupported),
        }
    }
}

// ------------------------------------------------------- latency proxy

/// A TCP forwarder that delays every byte by `one_way` in each direction, so
/// a request-reply pair costs `2 × one_way` like on a real long-distance link.
pub struct LatencyProxy {
    pub port: u16,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for LatencyProxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn delayed_copy(
    mut from: tokio::net::tcp::OwnedReadHalf,
    mut to: tokio::net::tcp::OwnedWriteHalf,
    delay: Duration,
) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(Instant, Vec<u8>)>();
    let reader = tokio::spawn(async move {
        let mut buf = vec![0u8; 64 * 1024];
        while let Ok(n) = from.read(&mut buf).await {
            if n == 0 || tx.send((Instant::now() + delay, buf[..n].to_vec())).is_err() {
                break;
            }
        }
    });
    while let Some((due, bytes)) = rx.recv().await {
        tokio::time::sleep_until(due.into()).await;
        if to.write_all(&bytes).await.is_err() {
            break;
        }
    }
    reader.abort();
}

impl LatencyProxy {
    pub async fn start(target_port: u16, one_way: Duration) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let Ok(server) = TcpStream::connect(("127.0.0.1", target_port)).await else { continue };
                let _ = client.set_nodelay(true);
                let _ = server.set_nodelay(true);
                let (cr, cw) = client.into_split();
                let (sr, sw) = server.into_split();
                tokio::spawn(delayed_copy(cr, sw, one_way));
                tokio::spawn(delayed_copy(sr, cw, one_way));
            }
        });
        Self { port, task }
    }
}

/// Write `key` as an OpenSSH private key file, optionally encrypted.
pub fn write_key_file(dir: &Path, name: &str, key: &PrivateKey, passphrase: Option<&str>) -> PathBuf {
    let key = match passphrase {
        Some(p) => key.encrypt(&mut russh::keys::key::safe_rng(), p).unwrap(),
        None => key.clone(),
    };
    let path = dir.join(name);
    std::fs::write(&path, key.to_openssh(ssh_key::LineEnding::LF).unwrap().as_bytes()).unwrap();
    path
}
