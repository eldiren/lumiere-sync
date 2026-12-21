//! One suite run against every backend (spec §12.2). Call [`run_all`] with a
//! backend and an empty, writable base folder.

use bytes::Bytes;
use futures::StreamExt;
use ls_vfs::*;

use crate::payload;

macro_rules! check {
    ($cond:expr, $($arg:tt)+) => {
        if !$cond {
            return Err(Error::other(format!("conformance: {}", format!($($arg)+))));
        }
    };
}

async fn read_range_all(b: &dyn Backend, p: &VPath, r: std::ops::Range<u64>, pin: &VersionPin) -> Result<Vec<u8>> {
    let mut s = b.read_range(p, r, pin).await?;
    let mut out = Vec::new();
    while let Some(c) = s.next().await {
        out.extend_from_slice(&c?);
    }
    Ok(out)
}

/// Write `data` exercising whatever layout the writer has, out of order where allowed.
pub async fn write_exercising_layout(b: &dyn Backend, p: &VPath, data: &Bytes, mut o: WriteOptions) -> Result<Entry> {
    o.size = Some(data.len() as u64);
    let w = b.begin_write(p, o).await?;
    let res: Result<()> = async {
        match w.layout() {
            WriteLayout::Offset => {
                // Back half first, then front half.
                let mid = data.len() / 2;
                w.write_at(mid as u64, data.slice(mid..)).await?;
                w.write_at(0, data.slice(..mid)).await?;
            }
            WriteLayout::Parts { part_size } => {
                let ps = part_size as usize;
                let n = data.len().div_ceil(ps).max(1);
                // Odd parts first, then even ones.
                for pass in [1usize, 0] {
                    for i in (0..n).filter(|i| i % 2 == pass) {
                        let s = i * ps;
                        let e = (s + ps).min(data.len());
                        w.write_at(s as u64, data.slice(s..e)).await?;
                    }
                }
            }
            WriteLayout::Sequential { start } => {
                check!(start == 0, "fresh sequential writer must start at 0, got {start}");
                let mut off = 0;
                while off < data.len() {
                    let e = (off + 70_000).min(data.len());
                    w.write_at(off as u64, data.slice(off..e)).await?;
                    off = e;
                }
            }
        }
        w.sync().await
    }
    .await;
    match res {
        Ok(()) => w.finish().await,
        Err(e) => {
            let _ = w.abort(false).await;
            Err(e)
        }
    }
}

/// Size of the "large" object. Backends with big minimum part sizes get
/// enough data for at least two parts.
fn big_len(caps: &Capabilities) -> usize {
    match caps.parallel_write {
        ParallelWrite::Multipart(l) => (l.min_part as usize * 2 + 12_345).max(300_000),
        _ => 300_000,
    }
}

pub async fn run_all(b: &dyn Backend, base: &VPath) -> Result<()> {
    let caps = b.capabilities().clone();
    check!(caps.writable && caps.browse, "suite needs a writable, browsable backend");
    let d = base.join("conf")?;
    b.mkdir(&d).await?;
    b.mkdir(&d).await.map_err(|e| e.context("mkdir must succeed when the folder exists"))?;

    // --- small write / stat / read ------------------------------------
    let small = payload(1234, 1);
    let f1 = d.join("small file ünï.bin")?;
    let e = write_all(
        b,
        &f1,
        small.clone(),
        WriteOptions { overwrite: true, mtime_ms: Some(1_600_000_000_000), ..Default::default() },
    )
    .await?;
    check!(e.size == 1234, "finish() entry size {}", e.size);
    let st = b.stat(&f1).await?;
    check!(st.is_file() && st.size == 1234, "stat after write: {st:?}");
    check!(st.path == f1, "stat path {} != {}", st.path, f1);
    if caps.set_mtime != MtimeSupport::None {
        let m = st.mtime_ms.unwrap_or(0);
        check!((m - 1_600_000_000_000).abs() <= 2000, "mtime not preserved: {m}");
    }
    check!(read_all(b, &f1).await? == small, "read_all mismatch");
    let pin = VersionPin::from_entry(&st);
    if caps.range_read {
        check!(read_range_all(b, &f1, 100..300, &pin).await? == small[100..300], "range 100..300 mismatch");
        check!(read_range_all(b, &f1, 1000..1234, &pin).await? == small[1000..], "tail range mismatch");
        check!(read_range_all(b, &f1, 0..1, &pin).await? == small[..1], "one-byte range mismatch");
    }

    // --- missing things ---------------------------------------------------
    let missing = d.join("nope")?;
    check!(
        matches!(b.stat(&missing).await, Err(e) if e.kind == ErrorKind::NotFound),
        "stat of missing must be NotFound"
    );
    check!(b.read_range(&missing, 0..1, &VersionPin::none()).await.is_err(), "read of missing must fail");
    let r = b.delete(&[DeleteItem::file(missing.clone())]).await;
    check!(r.len() == 1, "delete must return one result per item");

    // --- large write exercising the layout ------------------------------
    let big = payload(big_len(&caps), 2);
    let f2 = d.join("sub/dir/big.bin")?;
    b.mkdir(&f2.parent().unwrap()).await?;
    let e = write_exercising_layout(b, &f2, &big, WriteOptions { overwrite: true, ..Default::default() }).await?;
    check!(e.size == big.len() as u64, "big size {}", e.size);
    check!(read_all(b, &f2).await? == big, "big content mismatch");

    // --- nothing visible before finish; abort leaves nothing --------------
    let f3 = d.join("pending.bin")?;
    let w = b
        .begin_write(&f3, WriteOptions { size: Some(big.len() as u64), overwrite: true, ..Default::default() })
        .await?;
    match w.layout() {
        WriteLayout::Parts { part_size } => w.write_at(0, big.slice(..(part_size as usize).min(big.len()))).await?,
        _ => w.write_at(0, big.slice(..1000)).await?,
    }
    check!(stat_opt(b, &f3).await?.is_none(), "partial file visible under its final name before finish (SAFE-1)");
    w.abort(false).await?;
    check!(stat_opt(b, &f3).await?.is_none(), "aborted write left a file");
    let names: Vec<String> = list_all(b, &d, false).await?.into_iter().map(|e| e.name().to_string()).collect();
    check!(!names.iter().any(|n| n.contains("pending")), "abort left debris: {names:?}");

    // --- changed pin --------------------------------------------------------
    let old_pin = VersionPin::from_entry(&b.stat(&f1).await?);
    let small2 = payload(1300, 3);
    write_all(
        b,
        &f1,
        small2.clone(),
        WriteOptions { overwrite: true, mtime_ms: Some(1_650_000_000_000), ..Default::default() },
    )
    .await?;
    check!(read_all(b, &f1).await? == small2, "overwrite did not replace content");
    match b.read_range(&f1, 0..10, &old_pin).await {
        Err(e) => check!(e.kind == ErrorKind::Changed, "stale pin must give Changed, got {:?}: {e}", e.kind),
        Ok(_) => check!(false, "read with a stale pin succeeded (XFER-2)"),
    }

    // --- overwrite = false ----------------------------------------------------
    let r = write_all(b, &f1, small.clone(), WriteOptions { overwrite: false, ..Default::default() }).await;
    check!(
        matches!(&r, Err(e) if e.kind == ErrorKind::AlreadyExists),
        "overwrite=false must give AlreadyExists, got {r:?}"
    );
    check!(read_all(b, &f1).await? == small2, "overwrite=false damaged the existing file");

    // --- listing --------------------------------------------------------------
    let top = list_all(b, &d, false).await?;
    let mut names: Vec<(String, bool)> = top.iter().map(|e| (e.name().to_string(), e.is_dir())).collect();
    names.sort();
    check!(names == vec![("small file ünï.bin".to_string(), false), ("sub".to_string(), true)], "listing: {names:?}");
    check!(top.iter().all(|e| e.path.parent().as_ref() == Some(&d)), "listed paths must be full backend paths");
    let all = list_all(b, &d, true).await?;
    let mut rec: Vec<String> = all.iter().map(|e| e.path.strip_prefix(&d).unwrap().to_string()).collect();
    rec.sort();
    check!(
        rec == vec!["small file ünï.bin", "sub", "sub/dir", "sub/dir/big.bin"],
        "recursive listing must include folders and files: {rec:?}"
    );
    check!(b.stat(&d.join("sub")?).await?.is_dir(), "stat of folder must be Dir");
    let mut ls = b.list(&missing, false);
    let first = ls.next().await;
    check!(matches!(first, Some(Err(_))), "listing a missing folder must fail");

    // --- server copy ------------------------------------------------------------
    if caps.server_copy.is_some() {
        let c = d.join("copy.bin")?;
        let st = b.stat(&f2).await?;
        match b.server_copy(&f2, &c, &VersionPin::from_entry(&st)).await {
            Ok(e) => {
                check!(e.size == big.len() as u64, "copy size");
                check!(read_all(b, &c).await? == big, "copy content mismatch");
                check!(read_all(b, &f2).await? == big, "copy damaged the source");
                b.delete(&[DeleteItem::file(c)]).await.remove(0)?;
            }
            // A backend may decline at run time (e.g. no reflink on this disk).
            Err(e) => check!(e.kind == ErrorKind::Unsupported, "server_copy failed: {e}"),
        }
    }

    // --- rename -------------------------------------------------------------------
    if caps.rename != RenameSupport::None {
        let r1 = d.join("renamed.bin")?;
        b.native_rename(&f1, &r1, false).await?;
        check!(stat_opt(b, &f1).await?.is_none(), "rename left the source");
        check!(read_all(b, &r1).await? == small2, "rename lost content");
        // Refuse to clobber when asked not to.
        write_all(b, &f1, small.clone(), WriteOptions { overwrite: true, ..Default::default() }).await?;
        match b.native_rename(&f1, &r1, false).await {
            Err(e) => check!(e.kind == ErrorKind::AlreadyExists, "rename onto existing: {:?} {e}", e.kind),
            Ok(()) => check!(false, "rename with overwrite=false replaced an existing file (REN-6)"),
        }
        b.native_rename(&f1, &r1, true).await?;
        check!(read_all(b, &r1).await? == small, "rename with overwrite did not replace");
        b.native_rename(&r1, &f1, false).await?;
        if caps.rename == RenameSupport::Atomic {
            let s2 = d.join("sub2")?;
            b.native_rename(&d.join("sub")?, &s2, false).await?;
            check!(read_all(b, &s2.join("dir/big.bin")?).await? == big, "folder rename lost a file");
            b.native_rename(&s2, &d.join("sub")?, false).await?;
        }
        if caps.case_insensitive {
            let up = d.join("SMALL FILE ÜNÏ.BIN")?;
            b.native_rename(&f1, &up, false).await.map_err(|e| e.context("case-only rename (REN-9)"))?;
            let names: Vec<String> = list_all(b, &d, false).await?.into_iter().map(|e| e.name().to_string()).collect();
            check!(names.iter().any(|n| n == "SMALL FILE ÜNÏ.BIN"), "case-only rename had no effect: {names:?}");
            b.native_rename(&up, &f1, false).await?;
        }
    }

    // --- set_mtime ------------------------------------------------------------------
    if caps.set_mtime == MtimeSupport::Native {
        b.set_mtime(&f1, 1_500_000_000_000).await?;
        let m = b.stat(&f1).await?.mtime_ms.unwrap_or(0);
        check!((m - 1_500_000_000_000).abs() <= 2000, "set_mtime had no effect: {m}");
    }

    // --- resume an interrupted write ---------------------------------------------------
    let f4 = d.join("resume.bin")?;
    let w = b
        .begin_write(&f4, WriteOptions { size: Some(big.len() as u64), overwrite: true, ..Default::default() })
        .await?;
    let layout = w.layout();
    let first = match layout {
        WriteLayout::Parts { part_size } => (part_size as usize).min(big.len()),
        _ => 100_000,
    };
    w.write_at(0, big.slice(..first)).await?;
    w.sync().await?;
    let state = w.resume_state();
    w.abort(true).await?;
    if let Some(state) = state {
        let w = b
            .begin_write(
                &f4,
                WriteOptions {
                    size: Some(big.len() as u64),
                    overwrite: true,
                    resume: Some(state),
                    ..Default::default()
                },
            )
            .await?;
        let r: Result<()> = async {
            match w.layout() {
                WriteLayout::Sequential { start } => {
                    check!(start <= first as u64, "resumed sequential start {start} beyond what was written");
                    let mut off = start as usize;
                    while off < big.len() {
                        let e = (off + 70_000).min(big.len());
                        w.write_at(off as u64, big.slice(off..e)).await?;
                        off = e;
                    }
                }
                WriteLayout::Parts { part_size } => {
                    let held = w.completed();
                    check!(
                        held.iter().any(|r| r.start == 0),
                        "resumed multipart writer forgot its first part: {held:?}"
                    );
                    let mut off = part_size as usize;
                    while off < big.len() {
                        let e = (off + part_size as usize).min(big.len());
                        w.write_at(off as u64, big.slice(off..e)).await?;
                        off = e;
                    }
                }
                WriteLayout::Offset => w.write_at(first as u64, big.slice(first..)).await?,
            }
            Ok(())
        }
        .await;
        if let Err(e) = r {
            let _ = w.abort(false).await;
            return Err(e);
        }
        w.finish().await?;
        check!(read_all(b, &f4).await? == big, "resumed write produced wrong content");
        b.delete(&[DeleteItem::file(f4)]).await.remove(0)?;
    }

    // --- zero-byte object ------------------------------------------------------------------
    let z = d.join("zero")?;
    write_all(b, &z, Bytes::new(), WriteOptions { overwrite: true, ..Default::default() }).await?;
    check!(b.stat(&z).await?.size == 0, "zero-byte file size");
    check!(read_all(b, &z).await?.is_empty(), "zero-byte read");
    b.delete(&[DeleteItem::file(z)]).await.remove(0)?;

    // --- delete ------------------------------------------------------------------------------
    let res = b.delete(&[DeleteItem::file(f1.clone()), DeleteItem::file(f2.clone())]).await;
    check!(res.len() == 2 && res.iter().all(|r| r.is_ok()), "batch delete: {res:?}");
    check!(stat_opt(b, &f1).await?.is_none() && stat_opt(b, &f2).await?.is_none(), "deleted files still exist");
    // Real folders must delete cleanly; object stores remove their folder markers (VFS-1).
    for p in ["sub/dir", "sub"] {
        let r = b.delete(&[DeleteItem::dir(d.join(p)?)]).await.remove(0);
        if caps.real_directories {
            r?;
        }
    }
    let _ = b.delete(&[DeleteItem::dir(d.clone())]).await;
    let left = match stat_opt(b, &d).await? {
        None => vec![],
        Some(_) => list_all(b, &d, true).await.unwrap_or_default(),
    };
    check!(left.is_empty(), "cleanup left entries: {left:?}");
    Ok(())
}
