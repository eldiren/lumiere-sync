//! Local disk backend (BE-11, XFER-7, XFER-15, SAFE-1, SAFE-2).

use async_trait::async_trait;
use bytes::Bytes;
use futures::StreamExt;
use ls_vfs::*;
use std::fs::{self, File, Metadata};
use std::io::{Read, Seek, SeekFrom};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;

const READ_CHUNK: usize = 1 << 20;
pub const TEMP_SUFFIX: &str = ".lspart";

/// Local files under `root`, or the whole machine when `root` is `None`
/// (on Windows the first path component is then a drive such as `C:`).
#[derive(Clone)]
pub struct LocalBackend {
    root: Option<PathBuf>,
    caps: Arc<Capabilities>,
}

impl LocalBackend {
    pub fn new(root: Option<PathBuf>) -> Self {
        let mut c = Capabilities::minimal();
        c.rename = RenameSupport::Atomic;
        c.rename_overwrites = true;
        c.server_copy = Some(CopyLimits { max_single: None, multipart_copy: false });
        c.range_read = true;
        c.parallel_write = ParallelWrite::Offset;
        c.real_directories = true;
        c.set_mtime = MtimeSupport::Native;
        c.checksums = vec![
            ChecksumKind::Blake3,
            ChecksumKind::Md5,
            ChecksumKind::Sha1,
            ChecksumKind::Sha256,
            ChecksumKind::Crc32c,
        ];
        c.max_connections_hint = 8;
        c.name_rules = if cfg!(windows) { NameRules::Windows } else { NameRules::Posix };
        c.case_insensitive = cfg!(any(windows, target_os = "macos"));
        c.delete_batch = 256;
        c.trash = true;
        Self { root, caps: Arc::new(c) }
    }
    pub fn whole_machine() -> Self {
        Self::new(None)
    }
    pub fn rooted(root: impl Into<PathBuf>) -> Self {
        Self::new(Some(root.into()))
    }

    /// Convert an OS path into (backend, VPath) for the whole-machine backend.
    pub fn vpath_for(os: &Path) -> Result<VPath> {
        let abs = std::path::absolute(os)?;
        let s = abs.to_string_lossy().replace('\\', "/");
        let s = s.trim_start_matches("//?/");
        VPath::parse(s)
    }

    /// OS path for a VPath (with the `\\?\` prefix on Windows so paths over
    /// 260 characters work — BE-11).
    pub fn os_path(&self, p: &VPath) -> Result<PathBuf> {
        let rel = p.as_str();
        match &self.root {
            Some(r) => {
                let mut out = long_path(r);
                for c in p.components() {
                    check_component(c)?;
                    out.push(c);
                }
                Ok(out)
            }
            None => {
                if cfg!(windows) {
                    if rel.is_empty() {
                        return Err(Error::new(ErrorKind::InvalidPath, "no drive selected"));
                    }
                    let mut comps = p.components();
                    let drive = comps.next().unwrap_or("");
                    if !(drive.len() == 2 && drive.ends_with(':') && drive.as_bytes()[0].is_ascii_alphabetic()) {
                        return Err(Error::new(
                            ErrorKind::InvalidPath,
                            format!("expected a drive like C:, got {drive}"),
                        ));
                    }
                    let mut out = PathBuf::from(format!(r"\\?\{}\", drive.to_ascii_uppercase()));
                    for c in comps {
                        check_component(c)?;
                        out.push(c);
                    }
                    Ok(out)
                } else {
                    let mut out = PathBuf::from("/");
                    for c in p.components() {
                        out.push(c);
                    }
                    Ok(out)
                }
            }
        }
    }

    /// OS path for something about to be created. On Windows this also
    /// refuses names the system would not keep as written or that other
    /// programs cannot open: device names (`CON`, `NUL`, `COM1`…) and names
    /// ending in a dot or a space (SEC-4). Existing files with such names can
    /// still be read, renamed away and deleted through [`Self::os_path`].
    pub fn os_path_for_new(&self, p: &VPath) -> Result<PathBuf> {
        let os = self.os_path(p)?;
        if cfg!(windows) {
            let skip = if self.root.is_none() { 1 } else { 0 };
            if let Some(bad) = p.components().skip(skip).find(|c| !NameRules::Windows.is_legal(c)) {
                return Err(Error::new(ErrorKind::InvalidPath, format!("name not allowed on Windows: {bad}")));
            }
        }
        Ok(os)
    }

    fn is_drive_list(&self, p: &VPath) -> bool {
        cfg!(windows) && self.root.is_none() && p.is_root()
    }
}

fn check_component(c: &str) -> Result<()> {
    if cfg!(windows) && (c.contains('\\') || c.contains(':')) {
        return Err(Error::new(ErrorKind::InvalidPath, format!("name not allowed on Windows: {c}")));
    }
    Ok(())
}

#[cfg(windows)]
fn long_path(p: &Path) -> PathBuf {
    let abs = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    let s = abs.to_string_lossy();
    if s.starts_with(r"\\?\") {
        abs
    } else if let Some(unc) = s.strip_prefix(r"\\") {
        PathBuf::from(format!(r"\\?\UNC\{unc}"))
    } else {
        PathBuf::from(format!(r"\\?\{s}"))
    }
}
#[cfg(not(windows))]
fn long_path(p: &Path) -> PathBuf {
    std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf())
}

fn to_ms(t: SystemTime) -> i64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_millis() as i64,
        Err(e) => -(e.duration().as_millis() as i64),
    }
}
fn from_ms(ms: i64) -> SystemTime {
    if ms >= 0 {
        UNIX_EPOCH + Duration::from_millis(ms as u64)
    } else {
        UNIX_EPOCH - Duration::from_millis((-ms) as u64)
    }
}

fn entry_from(path: VPath, os: &Path, md: &Metadata, with_id: bool) -> Entry {
    let ft = md.file_type();
    let kind = if ft.is_symlink() {
        EntryKind::Symlink
    } else if ft.is_dir() {
        EntryKind::Dir
    } else {
        EntryKind::File
    };
    let mut e = Entry::new(path, kind, if kind == EntryKind::File { md.len() } else { 0 });
    e.mtime_ms = md.modified().ok().map(to_ms);
    if kind == EntryKind::Symlink {
        e.link_target = fs::read_link(os).ok().map(|t| t.to_string_lossy().into_owned());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        e.unix_mode = Some(md.mode());
        e.file_id = Some(format!("{}:{}", md.dev(), md.ino()));
    }
    #[cfg(not(unix))]
    if with_id && kind == EntryKind::File {
        e.file_id = file_id::get_file_id(os).ok().map(|id| format!("{id:?}"));
    }
    let _ = with_id;
    e
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f).await.map_err(|e| Error::other(format!("I/O task failed: {e}")))?
}

fn ctx<T>(r: std::io::Result<T>, what: &str, p: &Path) -> Result<T> {
    r.map_err(|e| {
        let shown = p.to_string_lossy();
        let shown = shown.trim_start_matches(r"\\?\");
        Error::from(e).context(format!("{what} {shown}"))
    })
}

#[cfg(windows)]
fn list_drives() -> Vec<String> {
    let mask = unsafe { windows_sys::Win32::Storage::FileSystem::GetLogicalDrives() };
    (0..26).filter(|i| mask & (1 << i) != 0).map(|i| format!("{}:", (b'A' + i as u8) as char)).collect()
}
#[cfg(not(windows))]
fn list_drives() -> Vec<String> {
    vec![]
}

fn pwrite(f: &File, mut buf: &[u8], mut off: u64) -> std::io::Result<()> {
    while !buf.is_empty() {
        #[cfg(windows)]
        let n = std::os::windows::fs::FileExt::seek_write(f, buf, off)?;
        #[cfg(unix)]
        let n = std::os::unix::fs::FileExt::write_at(f, buf, off)?;
        if n == 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::WriteZero, "disk refused the write"));
        }
        buf = &buf[n..];
        off += n as u64;
    }
    Ok(())
}

/// XFER-7: avoid a slow zero-fill when segments land at high offsets first.
#[cfg(windows)]
fn make_sparse(f: &File) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::FSCTL_SET_SPARSE;
    let mut ret = 0u32;
    unsafe {
        DeviceIoControl(
            f.as_raw_handle() as _,
            FSCTL_SET_SPARSE,
            std::ptr::null(),
            0,
            std::ptr::null_mut(),
            0,
            &mut ret,
            std::ptr::null_mut(),
        );
    }
}
#[cfg(not(windows))]
fn make_sparse(_f: &File) {}

fn same_file(a: &Path, b: &Path) -> bool {
    match (file_id::get_file_id(a), file_id::get_file_id(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

/// When a file was created, and on Unix which file it is: together they
/// tell a file from one that later took its name.
fn born(md: &fs::Metadata) -> serde_json::Value {
    let created =
        md.created().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_nanos() as u64);
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::MetadataExt;
        Some((md.dev(), md.ino()))
    };
    #[cfg(not(unix))]
    let file: Option<(u64, u64)> = None;
    serde_json::json!({ "created": created, "file": file })
}

fn temp_name(final_name: &str) -> String {
    // Keep temp names within common 255-unit limits without cutting short names.
    let mut stem: String = final_name.to_string();
    while stem.encode_utf16().count() > 200 {
        stem.pop();
    }
    format!("{stem}.{:08x}{TEMP_SUFFIX}", rand::random::<u32>())
}

#[async_trait]
impl Backend for LocalBackend {
    fn capabilities(&self) -> &Capabilities {
        &self.caps
    }
    fn endpoint_id(&self) -> String {
        // One computer, whatever folder a backend starts in. `full_path` tells the
        // folders apart: `ls_vfs::same_paths` keeps renames and server-side copies
        // from mixing them up, and `ls_vfs::is_within` sees where they overlap.
        "local".into()
    }
    fn full_path(&self, p: &VPath) -> VPath {
        let Some(root) = &self.root else { return p.clone() };
        Self::vpath_for(root)
            .and_then(|r| VPath::parse(&format!("{}/{}", r.as_str(), p.as_str())))
            .unwrap_or_else(|_| p.clone())
    }
    fn display_name(&self) -> String {
        match &self.root {
            Some(r) => r.to_string_lossy().into_owned(),
            None => "This computer".into(),
        }
    }

    async fn stat(&self, p: &VPath) -> Result<Entry> {
        if self.is_drive_list(p) {
            return Ok(Entry::dir(VPath::root()));
        }
        let os = self.os_path(p)?;
        let p = p.clone();
        blocking(move || {
            let md = ctx(fs::symlink_metadata(&os), "cannot read", &os)?;
            Ok(entry_from(p, &os, &md, true))
        })
        .await
    }

    fn list(&self, p: &VPath, recursive: bool) -> EntryStream {
        let (tx, rx) = mpsc::channel::<Result<Vec<Entry>>>(8);
        if self.is_drive_list(p) {
            let drives: Vec<Entry> =
                list_drives().into_iter().filter_map(|d| VPath::parse(&d).ok()).map(Entry::dir).collect();
            return futures::stream::iter(vec![Ok(drives)]).boxed();
        }
        let me = self.clone();
        let p = p.clone();
        tokio::task::spawn_blocking(move || {
            let mut stack = vec![p];
            let mut first = true;
            while let Some(dir) = stack.pop() {
                let os = match me.os_path(&dir) {
                    Ok(o) => o,
                    Err(e) => {
                        let _ = tx.blocking_send(Err(e));
                        return;
                    }
                };
                let rd = match fs::read_dir(&os) {
                    Ok(r) => r,
                    Err(e) => {
                        // The requested folder failing is an error; an unreadable
                        // subfolder during a recursive walk is reported and skipped by
                        // the caller's choice, so surface it too.
                        let _ = tx.blocking_send(ctx(Err(e), "cannot list", &os));
                        if first {
                            return;
                        }
                        continue;
                    }
                };
                first = false;
                let mut batch = Vec::with_capacity(512);
                for de in rd {
                    let de = match de {
                        Ok(d) => d,
                        Err(e) => {
                            let _ = tx.blocking_send(ctx(Err(e), "cannot list", &os));
                            continue;
                        }
                    };
                    let name = de.file_name();
                    let Some(name) = name.to_str() else {
                        // Non-UTF-8 names cannot be represented in a VPath yet; skip visibly.
                        tracing::warn!(?name, "skipping a name that is not valid Unicode");
                        continue;
                    };
                    let Ok(child) = dir.join(name) else { continue };
                    let Ok(md) = de.metadata() else { continue };
                    let e = entry_from(child.clone(), &de.path(), &md, false);
                    if recursive && e.kind == EntryKind::Dir {
                        stack.push(child);
                    }
                    batch.push(e);
                    if batch.len() >= 512 && tx.blocking_send(Ok(std::mem::take(&mut batch))).is_err() {
                        return;
                    }
                }
                if !batch.is_empty() && tx.blocking_send(Ok(batch)).is_err() {
                    return;
                }
            }
        });
        tokio_stream_from(rx)
    }

    async fn read_range(&self, p: &VPath, r: Range<u64>, pin: &VersionPin) -> Result<ByteStream> {
        let os = self.os_path(p)?;
        let pin = pin.clone();
        let vp = p.clone();
        let (tx, rx) = mpsc::channel::<Result<Bytes>>(4);
        let mut f = blocking({
            let os = os.clone();
            move || {
                let f = ctx(File::open(&os), "cannot open", &os)?;
                let md = ctx(f.metadata(), "cannot read", &os)?;
                if md.is_dir() {
                    return Err(Error::new(ErrorKind::InvalidPath, format!("{vp} is a folder")));
                }
                if !pin.is_empty() && !pin.matches(&entry_from(vp.clone(), &os, &md, false)) {
                    return Err(Error::new(ErrorKind::Changed, format!("{vp} changed on disk")));
                }
                Ok(f)
            }
        })
        .await?;
        tokio::task::spawn_blocking(move || {
            if let Err(e) = f.seek(SeekFrom::Start(r.start)) {
                let _ = tx.blocking_send(Err(e.into()));
                return;
            }
            let mut left = r.end.saturating_sub(r.start);
            while left > 0 {
                let want = (left as usize).min(READ_CHUNK);
                let mut buf = vec![0u8; want];
                match f.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        buf.truncate(n);
                        left -= n as u64;
                        if tx.blocking_send(Ok(Bytes::from(buf))).is_err() {
                            return;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        let _ = tx.blocking_send(Err(e.into()));
                        return;
                    }
                }
            }
        });
        Ok(tokio_stream_from(rx))
    }

    async fn begin_write(&self, p: &VPath, o: WriteOptions) -> Result<Box<dyn PartWriter>> {
        let final_os = self.os_path_for_new(p)?;
        let vp = p.clone();
        blocking(move || {
            let parent = final_os
                .parent()
                .ok_or_else(|| Error::new(ErrorKind::InvalidPath, "cannot write to a root"))?
                .to_path_buf();
            let name = vp.name().to_string();
            match fs::symlink_metadata(&final_os) {
                Ok(md) if md.is_dir() => {
                    return Err(Error::new(ErrorKind::AlreadyExists, format!("a folder named {name} is in the way")));
                }
                Ok(_) if !o.overwrite => {
                    return Err(Error::new(ErrorKind::AlreadyExists, format!("{vp} already exists")));
                }
                _ => {}
            }
            ctx(fs::create_dir_all(&parent), "cannot create folder", &parent)?;
            let resumed = o
                .resume
                .as_ref()
                .and_then(|v| v.get("temp"))
                .and_then(|v| v.as_str())
                .filter(|t| t.ends_with(TEMP_SUFFIX) && !t.contains(['/', '\\']))
                .map(|t| parent.join(t))
                .filter(|t| t.is_file());
            let mut direct_token = None;
            let (temp_os, file) = if o.direct {
                // Written in place there is no temp file to recognise an earlier
                // attempt by. The token names the file that attempt created; if
                // that file is gone or is another one now (deleted or replaced
                // while the app was not running), this is a fresh start with a
                // new token, and the caller must not trust ranges it recorded.
                let earlier = o.resume.as_ref().filter(|t| t.get("direct").is_some());
                let same = earlier.is_some_and(|t| {
                    fs::symlink_metadata(&final_os).is_ok_and(|md| {
                        md.is_file() && o.size.is_none_or(|s| md.len() == s) && t.get("born") == Some(&born(&md))
                    })
                });
                let f = ctx(
                    fs::OpenOptions::new().write(true).create(true).truncate(!same).open(&final_os),
                    "cannot create",
                    &final_os,
                )?;
                let nonce = match earlier.and_then(|t| t.get("nonce")).filter(|_| same) {
                    Some(n) => n.clone(),
                    None => serde_json::json!(rand::random::<u32>()),
                };
                let md = ctx(f.metadata(), "cannot read", &final_os)?;
                direct_token = Some(serde_json::json!({ "direct": true, "born": born(&md), "nonce": nonce }));
                (final_os.clone(), f)
            } else if let Some(t) = resumed {
                let f = ctx(fs::OpenOptions::new().write(true).open(&t), "cannot reopen", &t)?;
                (t, f)
            } else {
                let t = parent.join(temp_name(&name));
                let f = ctx(fs::OpenOptions::new().write(true).create_new(true).open(&t), "cannot create", &t)?;
                (t, f)
            };
            if let Some(size) = o.size
                && ctx(file.metadata(), "cannot read", &temp_os)?.len() != size
            {
                make_sparse(&file);
                if let Err(e) = file.set_len(size) {
                    drop(file);
                    if !o.direct {
                        let _ = fs::remove_file(&temp_os);
                    }
                    return ctx(Err(e), "cannot reserve space for", &final_os);
                }
            }
            Ok(Box::new(LocalWriter { vp, final_os, temp_os, file: Arc::new(file), opts: o, direct_token })
                as Box<dyn PartWriter>)
        })
        .await
    }

    async fn mkdir(&self, p: &VPath) -> Result<()> {
        let os = self.os_path_for_new(p)?;
        blocking(move || ctx(fs::create_dir_all(&os), "cannot create folder", &os)).await
    }

    async fn delete(&self, items: &[DeleteItem]) -> Vec<Result<()>> {
        let mut out = Vec::with_capacity(items.len());
        for it in items {
            let os = match self.os_path(&it.path) {
                Ok(o) => o,
                Err(e) => {
                    out.push(Err(e));
                    continue;
                }
            };
            let (is_dir, permanent) = (it.is_dir, it.permanent);
            out.push(
                blocking(move || {
                    if !permanent {
                        // The recycle bin API does not understand \\?\ paths.
                        let plain = PathBuf::from(os.to_string_lossy().trim_start_matches(r"\\?\").to_string());
                        return trash::delete(&plain)
                            .map_err(|e| Error::other(format!("cannot move to the recycle bin: {e}")));
                    }
                    if is_dir {
                        ctx(fs::remove_dir(&os), "cannot remove folder", &os)
                    } else {
                        ctx(fs::remove_file(&os), "cannot delete", &os)
                    }
                })
                .await,
            );
        }
        out
    }

    async fn native_rename(&self, from: &VPath, to: &VPath, overwrite: bool) -> Result<()> {
        let (a, b) = (self.os_path(from)?, self.os_path_for_new(to)?);
        let to = to.clone();
        blocking(move || {
            ctx(fs::symlink_metadata(&a), "cannot read", &a)?;
            if let Ok(md) = fs::symlink_metadata(&b) {
                // A case-only rename "exists" because it is the same file (REN-9).
                if !same_file(&a, &b) {
                    if !overwrite {
                        return Err(Error::new(ErrorKind::AlreadyExists, format!("{to} already exists")));
                    }
                    if md.is_dir() {
                        return Err(Error::new(
                            ErrorKind::AlreadyExists,
                            format!("a folder named {} is in the way", to.name()),
                        ));
                    }
                }
            }
            if let Some(parent) = b.parent() {
                ctx(fs::create_dir_all(parent), "cannot create folder", parent)?;
            }
            ctx(fs::rename(&a, &b), "cannot rename", &a)
        })
        .await
    }

    /// Instant clone where the filesystem supports it (ReFS, APFS, Btrfs, XFS).
    /// Otherwise `Unsupported`, and the transfer engine copies with progress,
    /// cancel and resume.
    async fn server_copy(&self, from: &VPath, to: &VPath, pin: &VersionPin) -> Result<Entry> {
        let (a, b) = (self.os_path(from)?, self.os_path_for_new(to)?);
        let (from, to2, pin) = (from.clone(), to.clone(), pin.clone());
        blocking(move || {
            let md = ctx(fs::metadata(&a), "cannot read", &a)?;
            if !pin.is_empty() && !pin.matches(&entry_from(from.clone(), &a, &md, false)) {
                return Err(Error::new(ErrorKind::Changed, format!("{from} changed on disk")));
            }
            let parent = b.parent().ok_or_else(|| Error::new(ErrorKind::InvalidPath, "cannot write to a root"))?;
            ctx(fs::create_dir_all(parent), "cannot create folder", parent)?;
            let tmp = parent.join(temp_name(to2.name()));
            if reflink_copy::reflink(&a, &tmp).is_err() {
                let _ = fs::remove_file(&tmp);
                return Err(Error::unsupported("instant clone on this disk"));
            }
            if let Ok(f) = fs::OpenOptions::new().write(true).open(&tmp)
                && let Ok(m) = md.modified()
            {
                let _ = f.set_modified(m);
            }
            if let Err(e) = fs::rename(&tmp, &b) {
                let _ = fs::remove_file(&tmp);
                return ctx(Err(e), "cannot finish", &b);
            }
            let md = ctx(fs::symlink_metadata(&b), "cannot read", &b)?;
            Ok(entry_from(to2, &b, &md, true))
        })
        .await
    }

    async fn checksum(&self, p: &VPath, kind: ChecksumKind) -> Result<Option<Checksum>> {
        let os = self.os_path(p)?;
        blocking(move || {
            let mut f = ctx(File::open(&os), "cannot open", &os)?;
            let mut h = crate::local::hasher::Hasher::new(kind);
            let mut buf = vec![0u8; READ_CHUNK];
            loop {
                match f.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => h.update(&buf[..n]),
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => return ctx(Err(e), "cannot read", &os),
                }
            }
            Ok(Some(Checksum { kind, hex: h.finish() }))
        })
        .await
    }

    async fn set_mtime(&self, p: &VPath, mtime_ms: i64) -> Result<()> {
        let os = self.os_path(p)?;
        blocking(move || {
            let f = ctx(fs::OpenOptions::new().write(true).open(&os), "cannot open", &os)?;
            ctx(f.set_modified(from_ms(mtime_ms)), "cannot set the modification time of", &os)
        })
        .await
    }

    async fn free_space(&self, p: &VPath) -> Result<Option<u64>> {
        if self.is_drive_list(p) {
            return Ok(None);
        }
        let mut os = self.os_path(p)?;
        blocking(move || {
            // Walk up to the nearest existing folder.
            while !os.exists() {
                if !os.pop() {
                    return Ok(None);
                }
            }
            Ok(fs4::available_space(&os).ok())
        })
        .await
    }
}

fn tokio_stream_from<T: Send + 'static>(mut rx: mpsc::Receiver<T>) -> futures::stream::BoxStream<'static, T> {
    futures::stream::poll_fn(move |cx| rx.poll_recv(cx)).boxed()
}

struct LocalWriter {
    vp: VPath,
    final_os: PathBuf,
    temp_os: PathBuf,
    file: Arc<File>,
    opts: WriteOptions,
    /// Direct writes only: names the file this writer started or took up again.
    direct_token: Option<serde_json::Value>,
}

#[async_trait]
impl PartWriter for LocalWriter {
    fn layout(&self) -> WriteLayout {
        WriteLayout::Offset
    }
    async fn write_at(&self, offset: u64, data: Bytes) -> Result<()> {
        let f = self.file.clone();
        let shown = self.final_os.clone();
        blocking(move || ctx(pwrite(&f, &data, offset), "cannot write", &shown)).await
    }
    async fn sync(&self) -> Result<()> {
        let f = self.file.clone();
        let shown = self.final_os.clone();
        blocking(move || ctx(f.sync_data(), "cannot flush", &shown)).await
    }
    fn resume_state(&self) -> Option<serde_json::Value> {
        if self.opts.direct {
            return self.direct_token.clone();
        }
        self.temp_os.file_name().and_then(|n| n.to_str()).map(|n| serde_json::json!({ "temp": n }))
    }
    async fn finish(self: Box<Self>) -> Result<Entry> {
        let LocalWriter { vp, final_os, temp_os, file, opts, .. } = *self;
        blocking(move || {
            if let Some(ms) = opts.mtime_ms {
                let _ = file.set_modified(from_ms(ms));
            }
            // SAFE-2: data is durable before the name appears.
            ctx(file.sync_all(), "cannot flush", &final_os)?;
            drop(file);
            if temp_os != final_os {
                if !opts.overwrite && fs::symlink_metadata(&final_os).is_ok() {
                    let _ = fs::remove_file(&temp_os);
                    return Err(Error::new(ErrorKind::AlreadyExists, format!("{vp} already exists")));
                }
                if let Err(e) = fs::rename(&temp_os, &final_os) {
                    let _ = fs::remove_file(&temp_os);
                    return ctx(Err(e), "cannot move the finished file into place at", &final_os);
                }
            }
            let md = ctx(fs::symlink_metadata(&final_os), "cannot read", &final_os)?;
            Ok(entry_from(vp, &final_os, &md, true))
        })
        .await
    }
    async fn abort(self: Box<Self>, keep_partial: bool) -> Result<()> {
        let LocalWriter { temp_os, file, opts, .. } = *self;
        blocking(move || {
            let _ = file.sync_data();
            drop(file);
            if !keep_partial && !opts.direct {
                let _ = fs::remove_file(&temp_os);
            }
            Ok(())
        })
        .await
    }
}

pub(crate) mod hasher {
    use ls_vfs::ChecksumKind;
    use md5::Digest;
    pub enum Hasher {
        Blake3(Box<blake3::Hasher>),
        Md5(md5::Md5),
        Sha1(sha1::Sha1),
        Sha256(sha2::Sha256),
        Crc32c(u32),
    }
    impl Hasher {
        pub fn new(k: ChecksumKind) -> Self {
            match k {
                ChecksumKind::Blake3 => Self::Blake3(Box::new(blake3::Hasher::new())),
                ChecksumKind::Md5 => Self::Md5(md5::Md5::new()),
                ChecksumKind::Sha1 => Self::Sha1(sha1::Sha1::new()),
                ChecksumKind::Sha256 => Self::Sha256(sha2::Sha256::new()),
                ChecksumKind::Crc32c => Self::Crc32c(0),
            }
        }
        pub fn update(&mut self, d: &[u8]) {
            match self {
                Self::Blake3(h) => {
                    h.update(d);
                }
                Self::Md5(h) => h.update(d),
                Self::Sha1(h) => h.update(d),
                Self::Sha256(h) => h.update(d),
                Self::Crc32c(c) => *c = crc32c::crc32c_append(*c, d),
            }
        }
        pub fn finish(self) -> String {
            match self {
                Self::Blake3(h) => h.finalize().to_hex().to_string(),
                Self::Md5(h) => hex::encode(h.finalize()),
                Self::Sha1(h) => hex::encode(h.finalize()),
                Self::Sha256(h) => hex::encode(h.finalize()),
                Self::Crc32c(c) => format!("{c:08x}"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_used_as_a_remote_is_not_the_same_place_as_the_whole_machine() {
        // A server-side copy or a rename between two backends is only right
        // when a path means the same thing in both.
        let whole = LocalBackend::whole_machine();
        let (a, b) = (LocalBackend::rooted("/srv/a"), LocalBackend::rooted("/srv/b"));
        assert!(ls_vfs::same_paths(&whole, &LocalBackend::whole_machine()));
        assert!(ls_vfs::same_paths(&a, &LocalBackend::rooted("/srv/a")));
        assert!(!ls_vfs::same_paths(&a, &whole));
        assert!(!ls_vfs::same_paths(&a, &b));
    }

    #[test]
    fn overlapping_folders_are_seen_through_different_roots() {
        let whole = LocalBackend::whole_machine();
        let (a, b) = (LocalBackend::rooted("/srv/a"), LocalBackend::rooted("/srv/b"));
        let (top, x) = (VPath::root(), VPath::parse("x").unwrap());
        let a_in_whole = LocalBackend::vpath_for(Path::new("/srv/a")).unwrap();
        assert!(ls_vfs::is_same_item(&whole, &a_in_whole, &a, &top));
        assert!(ls_vfs::is_within(&whole, &a_in_whole, &a, &x));
        assert!(!ls_vfs::is_within(&a, &x, &whole, &a_in_whole));
        assert!(!ls_vfs::is_within(&a, &top, &b, &x));
    }
}
