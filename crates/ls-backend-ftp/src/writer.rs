//! Uploads: one sequential `STOR`/`APPE` stream to a temporary name, renamed
//! into place on `finish` (SAFE-1).

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use bytes::Bytes;
use ls_vfs::{Entry, Error, ErrorKind, PartWriter, Result, VPath, WriteLayout, WriteOptions, check_untrusted_name};
use serde_json::json;
use suppaftp::FtpError;
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;

use crate::Inner;
use crate::conn::{Fail, IO_TIMEOUT, Lease, Xfer, io_error, op};

const TEMP_SUFFIX: &str = ".lspart";
/// Largest slice written between timeout checks.
const WRITE_CHUNK: usize = 256 * 1024;

fn random_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut h = RandomState::new().build_hasher();
    h.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
    h.write_u128(SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
    format!("{:012x}", h.finish() & 0xffff_ffff_ffff)
}

/// Temporary name for an upload of `name`: `<name>.<id>.lspart`.
pub(crate) fn temp_name(name: &str) -> String {
    format!("{name}.{}{TEMP_SUFFIX}", random_id())
}

/// Name of the partial file recorded in a resume state, if the state belongs
/// to this target and cannot point anywhere else.
pub(crate) fn resume_temp(state: &serde_json::Value, p: &VPath, direct: bool) -> Option<String> {
    if state.get("path")?.as_str()? != p.as_str() || state.get("direct")?.as_bool()? != direct {
        return None;
    }
    let temp = state.get("temp")?.as_str()?;
    let name = p.name();
    let ok = if direct {
        temp == name
    } else {
        check_untrusted_name(temp).is_ok()
            && temp.len() > name.len() + 1 + TEMP_SUFFIX.len()
            && temp.starts_with(name)
            && temp[name.len()..].starts_with('.')
            && temp.ends_with(TEMP_SUFFIX)
            && !temp.contains(['\r', '\n'])
    };
    ok.then(|| temp.to_string())
}

struct State {
    lease: Option<Lease>,
    xfer: Option<Xfer>,
    /// Offset the next `write_at` must have.
    pos: u64,
    failed: bool,
}

pub(crate) struct FtpWriter {
    inner: Arc<Inner>,
    path: VPath,
    /// Where the bytes go until `finish`; equals `path` for direct writes.
    temp: VPath,
    direct: bool,
    overwrite: bool,
    mtime_ms: Option<i64>,
    start: u64,
    st: Mutex<State>,
}

pub(crate) async fn begin(inner: Arc<Inner>, p: &VPath, o: WriteOptions) -> Result<Box<dyn PartWriter>> {
    if p.is_root() {
        return Err(Error::new(ErrorKind::InvalidPath, "cannot write to the backend root"));
    }
    inner.abs(p)?;
    let mut l = inner.pool.get().await?;
    let resumed = o.resume.as_ref().and_then(|s| resume_temp(s, p, o.direct));

    let existing = inner.stat_opt_on(&mut l, p).await?;
    if let Some(e) = &existing {
        if e.is_dir() {
            return Err(Error::new(ErrorKind::AlreadyExists, format!("a folder is in the way: {p}")));
        }
        // A resumed direct write finds its own partial file under the final name.
        if !o.overwrite && !(o.direct && resumed.is_some()) {
            return Err(Error::new(ErrorKind::AlreadyExists, format!("already exists: {p}")));
        }
    }

    let temp = match &resumed {
        Some(name) => p.with_name(name)?,
        None if o.direct => p.clone(),
        None => p.with_name(&temp_name(p.name()))?,
    };
    let mut start = 0u64;
    if resumed.is_some() {
        let held =
            if o.direct { existing.map(|e| e.size) } else { inner.stat_opt_on(&mut l, &temp).await?.map(|e| e.size) };
        start = held.unwrap_or(0);
        // More than the whole file cannot be a prefix of it: start over.
        if o.size.is_some_and(|total| start > total) {
            start = 0;
        }
    }

    let temp_abs = inner.abs(&temp)?;
    let refused = |f: Fail| f.into_error(ErrorKind::PermissionDenied).context(format!("starting upload of {p}"));
    let xfer = if start > 0 {
        match op!(l, |ftp| ftp.append_with_stream(&temp_abs)) {
            Ok(x) => x,
            // No APPE on this server: send the file again from the start.
            Err(f) if f.is_reply() && !f.broken && f.kind(ErrorKind::PermissionDenied) == ErrorKind::Unsupported => {
                start = 0;
                op!(l, |ftp| ftp.put_with_stream(&temp_abs)).map_err(refused)?
            }
            Err(f) => return Err(refused(f)),
        }
    } else {
        op!(l, |ftp| ftp.put_with_stream(&temp_abs)).map_err(refused)?
    };
    // The control connection is tied up until the data stream is closed.
    l.busy = true;
    Ok(Box::new(FtpWriter {
        inner,
        path: p.clone(),
        temp,
        direct: o.direct,
        overwrite: o.overwrite,
        mtime_ms: o.mtime_ms,
        start,
        st: Mutex::new(State { lease: Some(l), xfer: Some(xfer), pos: start, failed: false }),
    }))
}

/// Close the data stream and read the server's verdict on the upload.
async fn close_stream(st: &mut State, limit: Duration) -> Result<()> {
    let Some(xfer) = st.xfer.take() else { return Ok(()) };
    let r = match tokio::time::timeout(limit, xfer.finish()).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(Fail::from_ftp(e)),
        Err(_) => Err(Fail::timeout()),
    };
    if let Some(l) = st.lease.as_mut() {
        l.settle(r).map_err(|f| f.into_error(ErrorKind::PermissionDenied).context("finishing upload"))
    } else {
        r.map_err(|f| f.into_error(ErrorKind::PermissionDenied))
    }
}

impl FtpWriter {
    /// A usable connection: the writer's own, or a fresh one if that broke.
    async fn lease(&self, st: &mut State) -> Result<Lease> {
        match st.lease.take() {
            Some(l) if !l.broken && !l.busy => Ok(l),
            other => {
                // Free the slot before asking for another connection.
                drop(other);
                self.inner.pool.get().await
            }
        }
    }

    async fn remove_partial(&self, st: &mut State) -> Result<()> {
        let mut l = self.lease(st).await?;
        match self.inner.delete_on(&mut l, &self.temp, false).await {
            Err(e) if e.kind != ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    /// Everything after the last byte: verify, set the time, rename into place.
    async fn commit(&self, st: &mut State) -> Result<Entry> {
        close_stream(st, IO_TIMEOUT).await?;
        let mut l = self.lease(st).await?;
        let inner = &self.inner;
        if !self.direct && !self.overwrite && inner.stat_opt_on(&mut l, &self.path).await?.is_some() {
            st.lease = Some(l);
            return Err(Error::new(ErrorKind::AlreadyExists, format!("already exists: {}", self.path)));
        }
        if let (Some(ms), true) = (self.mtime_ms, inner.feats.mfmt) {
            // The content is what matters; a server refusing MFMT for this
            // file does not fail the upload.
            match inner.set_mtime_on(&mut l, &self.temp, ms).await {
                Err(e) if e.is_retryable() => return Err(e),
                _ => {}
            }
        }
        let held = inner.stat_on(&mut l, &self.temp).await?;
        if held.size != st.pos {
            st.lease = Some(l);
            return Err(Error::transient(format!(
                "upload of {} is incomplete: the server holds {} of {} bytes",
                self.path, held.size, st.pos
            )));
        }
        if !self.direct {
            inner.rename_on(&mut l, &self.temp, &self.path, true).await?;
        }
        let mut e = held;
        e.path = self.path.clone();
        Ok(e)
    }
}

#[async_trait]
impl PartWriter for FtpWriter {
    fn layout(&self) -> WriteLayout {
        WriteLayout::Sequential { start: self.start }
    }

    async fn write_at(&self, offset: u64, data: Bytes) -> Result<()> {
        let mut st = self.st.lock().await;
        if st.failed {
            return Err(Error::transient("this upload already failed"));
        }
        if offset != st.pos {
            return Err(Error::other(format!("FTP uploads are sequential: expected offset {}, got {offset}", st.pos)));
        }
        let Some(xfer) = st.xfer.as_mut() else {
            return Err(Error::other("upload is already closed"));
        };
        let mut failure = None;
        for chunk in data.chunks(WRITE_CHUNK) {
            match tokio::time::timeout(IO_TIMEOUT, xfer.write_all(chunk)).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    failure = Some(io_error(e, &format!("uploading {}", self.path)));
                    break;
                }
                Err(_) => {
                    failure = Some(Error::transient(format!("uploading {}: timed out", self.path)));
                    break;
                }
            }
        }
        let Some(mut err) = failure else {
            st.pos += data.len() as u64;
            return Ok(());
        };
        st.failed = true;
        // The server usually says why it closed the data connection (disk
        // full, quota): prefer that over "broken pipe".
        if let Some(xfer) = st.xfer.take() {
            let verdict = tokio::time::timeout(Duration::from_secs(5), xfer.finish()).await;
            match (verdict, st.lease.as_mut()) {
                (Ok(Err(FtpError::UnexpectedResponse(r))), Some(l)) => {
                    let f = Fail::from_ftp(FtpError::UnexpectedResponse(r));
                    l.busy = false;
                    l.broken |= f.broken;
                    err = f.into_error(ErrorKind::PermissionDenied).context(format!("uploading {}", self.path));
                }
                (_, Some(l)) => l.broken = true,
                _ => {}
            }
        }
        Err(err)
    }

    async fn sync(&self) -> Result<()> {
        let mut st = self.st.lock().await;
        if st.failed {
            return Err(Error::transient("this upload already failed"));
        }
        // FTP has no fsync. Push buffered bytes to the socket; how much the
        // server really holds is read back with SIZE when an upload resumes.
        if let Some(xfer) = st.xfer.as_mut() {
            match tokio::time::timeout(IO_TIMEOUT, xfer.flush()).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => return Err(io_error(e, &format!("uploading {}", self.path))),
                Err(_) => return Err(Error::transient(format!("uploading {}: timed out", self.path))),
            }
        }
        Ok(())
    }

    fn resume_state(&self) -> Option<serde_json::Value> {
        Some(json!({ "v": 1, "path": self.path.as_str(), "temp": self.temp.name(), "direct": self.direct }))
    }

    fn completed(&self) -> Vec<Range<u64>> {
        let mut held = Vec::new();
        if self.start > 0 {
            held.push(0..self.start);
        }
        held
    }

    async fn finish(self: Box<Self>) -> Result<Entry> {
        let mut guard = self.st.lock().await;
        let st = &mut *guard;
        let res = if st.failed { Err(Error::transient("this upload already failed")) } else { self.commit(st).await };
        if let Err(e) = &res {
            // After a network failure the partial file is worth keeping: a
            // retry resumes from it. Anything else would only leave debris.
            if !e.is_retryable() && !self.direct {
                drop(st.xfer.take());
                let _ = self.remove_partial(st).await;
            }
        }
        res
    }

    async fn abort(self: Box<Self>, keep_partial: bool) -> Result<()> {
        let mut guard = self.st.lock().await;
        let st = &mut *guard;
        // Closing the stream properly makes the server keep what it received.
        let _ = close_stream(st, Duration::from_secs(20)).await;
        if keep_partial {
            return Ok(());
        }
        self.remove_partial(st).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vp(s: &str) -> VPath {
        VPath::parse(s).unwrap()
    }

    #[test]
    fn temp_names_follow_safe_1() {
        let a = temp_name("movie.mkv");
        let b = temp_name("movie.mkv");
        assert!(a.starts_with("movie.mkv.") && a.ends_with(".lspart"), "{a}");
        assert_eq!(a.len(), "movie.mkv.".len() + 12 + ".lspart".len());
        assert_ne!(a, b);
    }

    #[test]
    fn resume_state_is_validated() {
        let p = vp("dir/movie.mkv");
        let good = json!({"v": 1, "path": "dir/movie.mkv", "temp": "movie.mkv.0123456789ab.lspart", "direct": false});
        assert_eq!(resume_temp(&good, &p, false).as_deref(), Some("movie.mkv.0123456789ab.lspart"));
        // Wrong target, wrong mode.
        assert_eq!(resume_temp(&good, &vp("dir/other.mkv"), false), None);
        assert_eq!(resume_temp(&good, &p, true), None);
        // A state must not be able to name another file.
        for bad in [
            "../x.lspart",
            "other.mkv.0123.lspart",
            "movie.mkv",
            "movie.mkv.lspart",
            "movie.mkv.1.lspart\r\nDELE x",
            "a/movie.mkv.1.lspart",
        ] {
            let s = json!({"path": "dir/movie.mkv", "temp": bad, "direct": false});
            assert_eq!(resume_temp(&s, &p, false), None, "{bad}");
        }
        let direct = json!({"path": "dir/movie.mkv", "temp": "movie.mkv", "direct": true});
        assert_eq!(resume_temp(&direct, &p, true).as_deref(), Some("movie.mkv"));
        assert_eq!(resume_temp(&json!({"junk": 1}), &p, false), None);
        assert_eq!(resume_temp(&json!("text"), &p, false), None);
    }
}
