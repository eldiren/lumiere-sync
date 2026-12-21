//! Turning a job description into journaled items. Scanning changes nothing
//! on any backend, so an interrupted scan is simply run again.

use crate::engine::{GUARD_PREFIX, Inner, JobCtl};
use crate::journal::NewItem;
use crate::model::*;
use futures::StreamExt;
use ls_backends::http::safe_name;
use ls_vfs::ops::{MoveMethod, plan_move};
use ls_vfs::{Backend, DynBackend, Entry, Error, ErrorKind, Result, VPath};
use std::collections::HashSet;
use std::sync::Arc;

pub(crate) struct ScanOutcome {
    pub method: Option<MoveMethod>,
    /// REN-8: the user chose "Copy instead"; scan again as a copy.
    pub convert_to_copy: bool,
}

const BATCH: usize = 2000;

struct Sink<'a> {
    inner: &'a Inner,
    job: JobId,
    buf: Vec<NewItem>,
}

impl<'a> Sink<'a> {
    fn new(inner: &'a Inner, job: JobId) -> Self {
        Self { inner, job, buf: Vec::with_capacity(BATCH) }
    }
    fn push(&mut self, it: NewItem) -> Result<()> {
        self.buf.push(it);
        if self.buf.len() >= BATCH {
            self.flush()?;
        }
        Ok(())
    }
    fn flush(&mut self) -> Result<()> {
        self.inner.journal.insert_items(self.job, &self.buf)?;
        self.buf.clear();
        Ok(())
    }
}

fn target_for(dest: &Dest, src: &Location) -> Result<Location> {
    match dest {
        Dest::Into(d) => d.join(src.name()),
        Dest::Exact(d) => Ok(d.clone()),
    }
}

fn rebase(base_src: &VPath, base_dst: &Location, p: &VPath) -> Result<Location> {
    let rel = p.strip_prefix(base_src).ok_or_else(|| Error::other(format!("{p} is outside {base_src}")))?;
    Ok(Location { remote: base_dst.remote.clone(), path: base_dst.path.join_path(&rel) })
}

fn skipped(op: Op, src: Location, why: &str) -> NewItem {
    let mut it = NewItem::new(1, op).src(src);
    it.preset = Some((ItemState::Skipped, why.to_string()));
    it
}

pub(crate) async fn scan(inner: &Arc<Inner>, job: &JobView, ctl: &JobCtl) -> Result<ScanOutcome> {
    let mut sink = Sink::new(inner, job.id);
    let mut out = ScanOutcome { method: None, convert_to_copy: false };
    match job.kind {
        JobKind::Copy => {
            let dest = job.spec.dest.as_ref().ok_or_else(|| Error::other("no destination"))?;
            for src in &job.spec.sources {
                scan_copy(inner, &mut sink, src, &target_for(dest, src)?).await?;
            }
        }
        JobKind::Move => {
            let dest = job.spec.dest.as_ref().ok_or_else(|| Error::other("no destination"))?;
            for src in &job.spec.sources {
                match scan_move(inner, ctl, &mut sink, src, &target_for(dest, src)?).await? {
                    None => {
                        out.convert_to_copy = true;
                        return Ok(out);
                    }
                    Some(m) => out.method = Some(more_emulated(out.method, m)),
                }
            }
        }
        JobKind::Delete => {
            for src in &job.spec.sources {
                scan_delete(inner, &mut sink, src, job.spec.options.permanent_delete).await?;
            }
        }
        JobKind::Download => scan_download(inner, job, ctl, &mut sink).await?,
        JobKind::Batch => {}
    }
    sink.flush()?;
    Ok(out)
}

fn more_emulated(a: Option<MoveMethod>, b: MoveMethod) -> MoveMethod {
    let rank = |m: MoveMethod| match m {
        MoveMethod::NativeRename => 0,
        MoveMethod::PerObjectMove => 1,
        MoveMethod::ServerCopyDelete => 2,
        MoveMethod::TransferDelete => 3,
    };
    match a {
        Some(a) if rank(a) >= rank(b) => a,
        _ => b,
    }
}

/// Walk a folder, emitting one item per file and collecting its sub-folders.
/// Returns `(all sub-folders, folders that have something in them)`.
async fn walk(
    b: &DynBackend,
    root: &VPath,
    mut each_file: impl FnMut(Entry) -> Result<()>,
) -> Result<(Vec<VPath>, HashSet<VPath>)> {
    let mut dirs = vec![];
    let mut non_empty: HashSet<VPath> = HashSet::new();
    let mut stream = b.list(root, true);
    while let Some(batch) = stream.next().await {
        for e in batch? {
            if let Some(parent) = e.path.parent()
                && &parent != root
            {
                non_empty.insert(parent);
            }
            if e.is_dir() {
                dirs.push(e.path.clone());
            } else {
                each_file(e)?;
            }
        }
    }
    dirs.sort();
    Ok((dirs, non_empty))
}

async fn scan_copy(inner: &Arc<Inner>, sink: &mut Sink<'_>, src: &Location, target: &Location) -> Result<()> {
    let sb = inner.backend(&src.remote).await?;
    let db = inner.backend(&target.remote).await?;
    let entry = sb.stat(&src.path).await?;
    if ls_vfs::is_same_item(&*sb, &src.path, &*db, &target.path) {
        return Err(Error::new(ErrorKind::InvalidPath, format!("{src} cannot be copied onto itself")));
    }
    if entry.is_file() {
        return sink.push(NewItem::new(1, Op::Transfer).src(src.clone()).dst(target.clone()).entry(&entry));
    }
    if !entry.is_dir() {
        return sink.push(skipped(Op::Transfer, src.clone(), "symbolic links are not copied"));
    }
    if ls_vfs::is_within(&*sb, &src.path, &*db, &target.path) {
        return Err(Error::new(ErrorKind::InvalidPath, format!("{} cannot be copied into itself", src.name())));
    }
    let real_dirs = db.capabilities().real_directories;
    let mut pending: Vec<NewItem> = vec![];
    let mut err = None;
    let (dirs, non_empty) = walk(&sb, &src.path, |e| {
        let s = Location { remote: src.remote.clone(), path: e.path.clone() };
        let item = if e.is_file() {
            match rebase(&src.path, target, &e.path) {
                Ok(d) => NewItem::new(1, Op::Transfer).src(s).dst(d).entry(&e),
                Err(x) => {
                    err = Some(x);
                    return Ok(());
                }
            }
        } else {
            skipped(Op::Transfer, s, "symbolic links are not copied")
        };
        pending.push(item);
        Ok(())
    })
    .await?;
    if let Some(e) = err {
        return Err(e);
    }
    // Folders first (phase 0). Object stores only need markers for empty folders (VFS-1).
    if real_dirs || (dirs.is_empty() && pending.is_empty()) {
        let mut m = NewItem::new(0, Op::Mkdir).dst(target.clone());
        m.is_dir = true;
        sink.push(m)?;
    }
    for d in &dirs {
        if real_dirs || !non_empty.contains(d) {
            let mut m = NewItem::new(0, Op::Mkdir).dst(rebase(&src.path, target, d)?);
            m.is_dir = true;
            sink.push(m)?;
        }
    }
    for it in pending {
        sink.push(it)?;
    }
    Ok(())
}

/// Returns `None` when the user chose to copy instead (REN-8).
async fn scan_move(
    inner: &Arc<Inner>,
    ctl: &JobCtl,
    sink: &mut Sink<'_>,
    src: &Location,
    target: &Location,
) -> Result<Option<MoveMethod>> {
    let sb = inner.backend(&src.remote).await?;
    let db = inner.backend(&target.remote).await?;
    let entry = sb.stat(&src.path).await?;
    let same = ls_vfs::same_paths(&*sb, &*db);
    let is_dir = entry.is_dir();
    if ls_vfs::is_same_item(&*sb, &src.path, &*db, &target.path) {
        sink.push(skipped(Op::NativeRename, src.clone(), "already there"))?;
        return Ok(Some(MoveMethod::NativeRename));
    }
    // REN-9.
    if is_dir && ls_vfs::is_within(&*sb, &src.path, &*db, &target.path) {
        return Err(Error::new(ErrorKind::InvalidPath, format!("{} cannot be moved into itself", src.name())));
    }
    let method = plan_move(sb.capabilities(), db.capabilities(), same, is_dir);
    if !method.is_emulated(is_dir) {
        let mut it = NewItem::new(1, Op::NativeRename).src(src.clone()).dst(target.clone()).entry(&entry);
        it.is_dir = is_dir;
        it.method = Some(method);
        sink.push(it)?;
        return Ok(Some(method));
    }

    // REN-8: find out before copying anything that the source cannot be deleted.
    if sb.delete_blocked(&src.path).await.unwrap_or(false) {
        if ctl.options.non_interactive {
            return Err(Error::new(
                ErrorKind::Locked,
                format!("{GUARD_PREFIX}{src} is protected by a retention lock and cannot be moved; copy it instead"),
            ));
        }
        let a = inner
            .ask(
                ctl.id,
                None,
                QuestionKind::DeleteBlocked { path: src.clone() },
                vec![Choice::CopyInstead, Choice::Cancel],
                false,
                &ctl.stop,
            )
            .await?;
        if a.choice == Choice::CopyInstead {
            return Ok(None);
        }
        ctl.cancel_all();
        return Err(Error::cancelled());
    }

    if !is_dir {
        if !entry.is_file() {
            sink.push(skipped(Op::MoveObject, src.clone(), "symbolic links are not moved"))?;
            return Ok(Some(method));
        }
        let mut it = NewItem::new(1, Op::MoveObject).src(src.clone()).dst(target.clone()).entry(&entry);
        it.method = Some(method);
        sink.push(it)?;
        return Ok(Some(method));
    }

    let dst_real = db.capabilities().real_directories;
    let mut pending: Vec<NewItem> = vec![];
    let mut err = None;
    let (dirs, non_empty) = walk(&sb, &src.path, |e| {
        let s = Location { remote: src.remote.clone(), path: e.path.clone() };
        if !e.is_file() {
            pending.push(skipped(Op::MoveObject, s, "symbolic links are not moved"));
            return Ok(());
        }
        match rebase(&src.path, target, &e.path) {
            Ok(d) => {
                let mut it = NewItem::new(1, Op::MoveObject).src(s).dst(d).entry(&e);
                it.method = Some(method);
                pending.push(it);
            }
            Err(x) => err = Some(x),
        }
        Ok(())
    })
    .await?;
    if let Some(e) = err {
        return Err(e);
    }
    if dst_real || (dirs.is_empty() && pending.is_empty()) {
        let mut m = NewItem::new(0, Op::Mkdir).dst(target.clone());
        m.is_dir = true;
        sink.push(m)?;
    }
    for d in &dirs {
        if dst_real || !non_empty.contains(d) {
            let mut m = NewItem::new(0, Op::Mkdir).dst(rebase(&src.path, target, d)?);
            m.is_dir = true;
            sink.push(m)?;
        }
    }
    for it in pending {
        sink.push(it)?;
    }
    // Phase 2: remove the emptied source folders, deepest first.
    for d in dirs.iter().rev() {
        let mut r = NewItem::new(2, Op::Rmdir).src(Location { remote: src.remote.clone(), path: d.clone() });
        r.is_dir = true;
        sink.push(r)?;
    }
    let mut r = NewItem::new(2, Op::Rmdir).src(src.clone());
    r.is_dir = true;
    sink.push(r)?;
    Ok(Some(method))
}

async fn scan_delete(inner: &Arc<Inner>, sink: &mut Sink<'_>, src: &Location, permanent: bool) -> Result<()> {
    let b = inner.backend(&src.remote).await?;
    let entry = b.stat(&src.path).await?;
    // VFS-4: the recycle bin takes a whole folder in one step.
    if b.capabilities().trash && !permanent {
        let mut it = NewItem::new(0, Op::Trash).src(src.clone());
        it.is_dir = entry.is_dir();
        it.size = entry.size;
        return sink.push(it);
    }
    if !entry.is_dir() {
        return sink.push(NewItem::new(0, Op::Delete).src(src.clone()));
    }
    let mut files = vec![];
    let (dirs, _) = walk(&b, &src.path, |e| {
        files.push(NewItem::new(0, Op::Delete).src(Location { remote: src.remote.clone(), path: e.path }));
        Ok(())
    })
    .await?;
    for f in files {
        sink.push(f)?;
    }
    for d in dirs.iter().rev() {
        let mut r = NewItem::new(1, Op::Rmdir).src(Location { remote: src.remote.clone(), path: d.clone() });
        r.is_dir = true;
        sink.push(r)?;
    }
    let mut r = NewItem::new(1, Op::Rmdir).src(src.clone());
    r.is_dir = true;
    sink.push(r)
}

async fn scan_download(inner: &Arc<Inner>, job: &JobView, ctl: &JobCtl, sink: &mut Sink<'_>) -> Result<()> {
    let url = job.spec.url.as_ref().ok_or_else(|| Error::other("no link"))?;
    let http = crate::exec::http_backend(inner, ctl).await?;
    // The probe tells us the size and the server's suggested name. If the
    // server is unreachable right now the transfer's own retries deal with it.
    let probed = match http.stat(&VPath::root()).await {
        Ok(e) => Some(e),
        Err(e) if e.is_retryable() => None,
        Err(e) => return Err(e),
    };
    let target = match job.spec.dest.as_ref().ok_or_else(|| Error::other("no destination"))? {
        Dest::Exact(d) => d.clone(),
        Dest::Into(d) => {
            let name = match &url.file_name {
                Some(n) if !n.trim().is_empty() => safe_name(n),
                _ => http.suggested_name(),
            };
            d.join(&name)?
        }
    };
    if let Some(parent) = target.parent()
        && !parent.path.is_root()
    {
        let mut m = NewItem::new(0, Op::Mkdir).dst(parent);
        m.is_dir = true;
        sink.push(m)?;
    }
    let mut it = NewItem::new(1, Op::Transfer).dst(target);
    if let Some(e) = &probed {
        it.size = e.size;
    }
    sink.push(it)
}

/// Journal the prepared actions of a batch job (synchronization).
pub(crate) async fn journal_actions(
    inner: &Arc<Inner>,
    job: JobId,
    spec: &JobSpec,
    actions: Vec<(i32, Action)>,
) -> Result<()> {
    let mut sink = Sink::new(inner, job);
    if !spec.expected.is_empty() && spec.expected.len() != actions.len() {
        return Err(Error::other("a batch needs one expectation per action"));
    }
    let mut expected = spec.expected.iter();
    for (phase, a) in actions {
        let mut item = match a {
            Action::Mkdir(l) => {
                let mut m = NewItem::new(phase, Op::Mkdir).dst(l);
                m.is_dir = true;
                m
            }
            Action::Copy { from, to, size } => {
                let mut it = NewItem::new(phase, Op::Transfer).src(from).dst(to);
                it.size = size;
                it
            }
            Action::Move { from, to, size } => {
                let sb = inner.backend(&from.remote).await?;
                let db = inner.backend(&to.remote).await?;
                let same = ls_vfs::same_paths(&*sb, &*db);
                let method = plan_move(sb.capabilities(), db.capabilities(), same, false);
                let op = if method.is_emulated(false) { Op::MoveObject } else { Op::NativeRename };
                let mut it = NewItem::new(phase, op).src(from).dst(to);
                it.size = size;
                it.method = Some(method);
                it
            }
            Action::Delete { at, is_dir } => {
                let b = inner.backend(&at.remote).await?;
                // A folder is only removed once it is empty, so there is
                // nothing to keep in a recycle bin; putting it there would
                // take along whatever appeared in it meanwhile.
                let op = if is_dir {
                    Op::Rmdir
                } else if b.capabilities().trash && !spec.options.permanent_delete {
                    Op::Trash
                } else {
                    Op::Delete
                };
                let mut it = NewItem::new(phase, op).src(at);
                it.is_dir = is_dir;
                it
            }
        };
        item.expected = expected.next().filter(|e| **e != Expected::default()).cloned();
        sink.push(item)?;
    }
    sink.flush()
}
