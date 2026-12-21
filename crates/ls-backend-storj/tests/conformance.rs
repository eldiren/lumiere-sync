//! Tests for the Storj backend.
//!
//! There are no Storj credentials in CI, so everything except
//! `real_network` runs the real helper binary in `--fake` mode: the process
//! handling, protocol, multiplexing, streaming, cancellation and all Rust
//! code are exercised for real; only the thin uplink adapter is replaced by
//! an in-memory store with Storj's semantics.
//!
//! `real_network` runs when `LSYNC_TEST_STORJ_ACCESS` and
//! `LSYNC_TEST_STORJ_BUCKET` are set.

use bytes::Bytes;
use futures::StreamExt;
use ls_backend_storj::{StorjBackend, StorjConfig, helper_file_name};
use ls_testkit::{conformance, payload, vp};
use ls_vfs::*;
use std::path::PathBuf;
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

const PART: u64 = 64 * 1024;

fn go_binary() -> Option<PathBuf> {
    let exe = if cfg!(windows) { "go.exe" } else { "go" };
    let mut dirs: Vec<PathBuf> =
        std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
    if let Some(l) = std::env::var_os("LOCALAPPDATA") {
        dirs.push(PathBuf::from(l).join("Programs/go/bin"));
    }
    dirs.push(PathBuf::from("/usr/local/go/bin"));
    dirs.into_iter().map(|d| d.join(exe)).find(|p| p.is_file())
}

/// Build (or find) the helper once per test binary. `None` means the tests
/// must be skipped; the reason has been printed.
fn helper() -> Option<PathBuf> {
    static HELPER: OnceLock<Option<PathBuf>> = OnceLock::new();
    HELPER
        .get_or_init(|| {
            if let Some(p) = std::env::var_os("LSYNC_STORJ_HELPER").map(PathBuf::from).filter(|p| p.is_file()) {
                return Some(p);
            }
            let src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../helpers/storj");
            let out = src.join("bin").join(helper_file_name());
            match go_binary() {
                Some(go) => {
                    // Always build: it is incremental, and a stale helper
                    // would test yesterday's protocol.
                    let st = Command::new(go)
                        .args(["build", "-trimpath", "-ldflags", "-s -w", "-o"])
                        .arg(&out)
                        .arg(".")
                        .current_dir(&src)
                        .env("CGO_ENABLED", "0")
                        .status();
                    match st {
                        Ok(s) if s.success() => Some(out),
                        other => panic!("building the Storj helper failed: {other:?}"),
                    }
                }
                None if out.is_file() => Some(out),
                None => {
                    eprintln!("SKIPPED: Go is not installed and {} does not exist", out.display());
                    None
                }
            }
        })
        .clone()
}

fn fake_cfg(bucket: Option<&str>) -> Option<StorjConfig> {
    Some(StorjConfig {
        access_grant: "fake-access-grant".into(),
        bucket: bucket.map(str::to_string),
        helper_path: Some(helper()?),
        fake: true,
        test_part_size: Some(PART),
        ..Default::default()
    })
}

async fn fake(bucket: Option<&str>) -> Option<StorjBackend> {
    Some(StorjBackend::connect(fake_cfg(bucket)?).await.expect("connect to fake helper"))
}

async fn put(b: &StorjBackend, path: &str, data: &Bytes) -> Entry {
    write_all(b, &vp(path), data.clone(), WriteOptions { overwrite: true, ..Default::default() }).await.unwrap()
}

async fn counter(b: &StorjBackend, name: &str) -> i64 {
    b.fake_counters().await.unwrap()[name]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn conformance_fixed_bucket() {
    let Some(b) = fake(Some("conf-bucket")).await else { return };
    conformance::run_all(&b, &vp("base")).await.unwrap();
    assert_eq!(b.display_name(), "storj://conf-bucket");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn conformance_fixed_bucket_with_prefix() {
    let Some(mut cfg) = fake_cfg(Some("conf-bucket")) else { return };
    cfg.prefix = "team/shared".into();
    let b = StorjBackend::connect(cfg).await.unwrap();
    conformance::run_all(&b, &vp("base")).await.unwrap();
    conformance::run_all(&b, &VPath::root()).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn conformance_all_buckets() {
    let Some(b) = fake(None).await else { return };
    // The first path component selects the bucket; mkdir creates it.
    conformance::run_all(&b, &vp("bucket-a/base")).await.unwrap();
    conformance::run_all(&b, &vp("bucket-b")).await.unwrap();
    let top: Vec<(String, bool)> = list_all(&b, &VPath::root(), false)
        .await
        .unwrap()
        .into_iter()
        .map(|e| (e.name().to_string(), e.is_dir()))
        .collect();
    assert!(top.contains(&("bucket-a".to_string(), true)) && top.contains(&("bucket-b".to_string(), true)), "{top:?}");
    assert!(b.stat(&vp("bucket-a")).await.unwrap().is_dir());
    assert_eq!(b.stat(&vp("no-such-bucket")).await.unwrap_err().kind, ErrorKind::NotFound);
    // An existing empty bucket lists as empty; a missing one is NotFound.
    assert!(list_all(&b, &vp("bucket-b"), true).await.unwrap().is_empty());
    assert_eq!(list_all(&b, &vp("no-such-bucket"), false).await.unwrap_err().kind, ErrorKind::NotFound);
    // Buckets are folders at the root and can be removed when empty.
    b.delete(&[DeleteItem::dir(vp("bucket-b"))]).await.remove(0).unwrap();
    assert_eq!(b.stat(&vp("bucket-b")).await.unwrap_err().kind, ErrorKind::NotFound);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sixteen_concurrent_range_downloads_share_one_helper() {
    let Some(mut cfg) = fake_cfg(Some("dl")) else { return };
    cfg.max_concurrent_segments = 16;
    cfg.test_read_delay_ms = 400; // every download is still open when the last one starts
    let b = StorjBackend::connect(cfg).await.unwrap();
    b.mkdir(&VPath::root()).await.unwrap();
    let data = payload(4 * 1024 * 1024, 7);
    let e = put(&b, "big.bin", &data).await;
    let pin = VersionPin::from_entry(&e);
    let pid = b.helper_pid().await;

    let seg = data.len() as u64 / 16;
    let reads = (0..16u64).map(|i| {
        let (b, pin) = (b.clone(), pin.clone());
        async move {
            let r = i * seg..(i + 1) * seg;
            let mut s = b.read_range(&vp("big.bin"), r.clone(), &pin).await.unwrap();
            let mut got = Vec::new();
            while let Some(c) = s.next().await {
                got.extend_from_slice(&c.unwrap());
            }
            (r, got)
        }
    });
    for (r, got) in futures::future::join_all(reads).await {
        assert!(got == data[r.start as usize..r.end as usize], "range {r:?} mismatch");
    }
    assert_eq!(b.helper_pid().await, pid, "all downloads must use the same helper process");
    assert_eq!(counter(&b, "peak_downloads").await, 16, "downloads were not multiplexed");
    assert_eq!(counter(&b, "active_downloads").await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn segment_cap_limits_simultaneous_downloads() {
    let Some(mut cfg) = fake_cfg(Some("cap")) else { return };
    cfg.max_concurrent_segments = 1; // one upload, or three downloads
    cfg.test_read_delay_ms = 150;
    let b = StorjBackend::connect(cfg).await.unwrap();
    assert_eq!(b.capabilities().max_connections_hint, 3);
    b.mkdir(&VPath::root()).await.unwrap();
    let data = payload(200_000, 9);
    put(&b, "f", &data).await;
    let reads = (0..9).map(|_| {
        let b = b.clone();
        async move { read_all(&b, &vp("f")).await.unwrap().len() }
    });
    assert!(futures::future::join_all(reads).await.into_iter().all(|n| n == 200_000));
    assert_eq!(counter(&b, "peak_downloads").await, 3, "BE-9 cap not applied");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dropping_a_download_cancels_it_and_the_helper_keeps_serving() {
    let Some(mut cfg) = fake_cfg(Some("cancel")) else { return };
    cfg.test_part_size = Some(4 * 1024 * 1024);
    let b = StorjBackend::connect(cfg).await.unwrap();
    b.mkdir(&VPath::root()).await.unwrap();
    // Much larger than the flow-control window, so the helper cannot have
    // finished sending when the stream is dropped.
    let size = 24 * 1024 * 1024usize;
    let data = payload(size, 11);
    let e = put(&b, "huge.bin", &data).await;
    let pin = VersionPin::from_entry(&e);
    let before = counter(&b, "bytes_downloaded").await;

    let mut s = b.read_range(&vp("huge.bin"), 0..size as u64, &pin).await.unwrap();
    let first = s.next().await.unwrap().unwrap();
    assert!(first == data[..first.len()]);
    assert_eq!(counter(&b, "active_downloads").await, 1, "stream should be parked on backpressure");
    drop(s);

    let mut active = 1;
    for _ in 0..200 {
        active = counter(&b, "active_downloads").await;
        if active == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(active, 0, "the helper kept the cancelled download open");
    let sent = counter(&b, "bytes_downloaded").await - before;
    assert!(sent < size as i64 / 2, "helper read {sent} bytes for a stream that was dropped after one chunk");

    // Same helper, still healthy.
    let pid = b.helper_pid().await;
    let mut s = b.read_range(&vp("huge.bin"), 1_000_000..1_100_000, &pin).await.unwrap();
    let mut got = Vec::new();
    while let Some(c) = s.next().await {
        got.extend_from_slice(&c.unwrap());
    }
    assert!(got == data[1_000_000..1_100_000]);
    assert_eq!(b.helper_pid().await, pid);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn killed_helper_is_restarted_transparently() {
    let Some(b) = fake(Some("restart")).await else { return };
    b.mkdir(&vp("a")).await.unwrap();
    let pid = b.helper_pid().await.expect("helper pid");

    // Idle kill: the very next call must just work.
    b.kill_helper().await;
    b.mkdir(&vp("after-kill")).await.expect("call right after the helper was killed");
    let pid2 = b.helper_pid().await.expect("helper pid");
    assert_ne!(pid, pid2, "a new helper process should be running");
    assert!(b.stat(&vp("after-kill")).await.unwrap().is_dir());

    // Kill while a download is parked mid-stream: that stream fails with a
    // retryable error, and the backend recovers.
    let data = payload(6 * 1024 * 1024, 5);
    let e = write_all(
        &b,
        &vp("f.bin"),
        data.clone(),
        WriteOptions { overwrite: true, part_size: Some(2 << 20), ..Default::default() },
    )
    .await
    .unwrap();
    let mut s = b.read_range(&vp("f.bin"), 0..e.size, &VersionPin::from_entry(&e)).await.unwrap();
    s.next().await.unwrap().unwrap();
    b.kill_helper().await;
    let mut err = None;
    while let Some(c) = s.next().await {
        if let Err(e) = c {
            err = Some(e);
            break;
        }
    }
    let err = err.expect("stream must report the lost helper, not end early");
    assert!(err.is_retryable(), "{err:?}");
    b.mkdir(&vp("again")).await.unwrap();
    assert_ne!(b.helper_pid().await.expect("helper pid"), pid2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn multipart_upload_resumes() {
    let Some(b) = fake(Some("resume")).await else { return };
    b.mkdir(&VPath::root()).await.unwrap();
    let ps = PART as usize;
    let data = payload(ps * 3 + 1000, 21); // four parts, the last one short
    let p = vp("dir/file.bin");
    let opts = || WriteOptions {
        size: Some(data.len() as u64),
        overwrite: true,
        mtime_ms: Some(1_600_000_000_123),
        ..Default::default()
    };

    let w = b.begin_write(&p, opts()).await.unwrap();
    assert_eq!(w.layout(), WriteLayout::Parts { part_size: PART });
    assert!(w.completed().is_empty());
    // Parts 0 and 2, concurrently.
    let (r0, r2) = tokio::join!(w.write_at(0, data.slice(..ps)), w.write_at(2 * PART, data.slice(2 * ps..3 * ps)));
    r0.unwrap();
    r2.unwrap();
    w.sync().await.unwrap();
    let state = w.resume_state().expect("multipart writer must be resumable");
    assert!(!state.to_string().contains("fake-access-grant"));
    w.abort(true).await.unwrap();

    assert_eq!(b.stat(&p).await.unwrap_err().kind, ErrorKind::NotFound, "nothing visible before commit");
    let ups = b.list_abandoned_uploads().await.unwrap();
    assert_eq!(ups.len(), 1);
    assert_eq!(ups[0].path, p);

    let w = b.begin_write(&p, WriteOptions { resume: Some(state.clone()), ..opts() }).await.unwrap();
    let mut held = w.completed();
    held.sort_by_key(|r| r.start);
    assert_eq!(held, vec![0..PART, 2 * PART..3 * PART]);
    // Finishing with a hole must be refused, not committed short.
    let w = match w.finish().await {
        Err(e) => {
            assert!(e.message.contains("incomplete"), "{e}");
            b.begin_write(&p, WriteOptions { resume: Some(state.clone()), ..opts() }).await.unwrap()
        }
        Ok(_) => panic!("finish with a missing part must fail"),
    };
    w.write_at(PART, data.slice(ps..2 * ps)).await.unwrap();
    w.write_at(3 * PART, data.slice(3 * ps..)).await.unwrap();
    let e = w.finish().await.unwrap();
    assert_eq!(e.size, data.len() as u64);
    assert_eq!(e.mtime_ms, Some(1_600_000_000_123));
    assert!(read_all(&b, &p).await.unwrap() == data);
    assert!(b.list_abandoned_uploads().await.unwrap().is_empty());

    // The upload is gone now: resuming with the old state starts afresh.
    let w = b.begin_write(&p, WriteOptions { resume: Some(state), ..opts() }).await.unwrap();
    assert!(w.completed().is_empty());
    let fresh = w.resume_state().unwrap();
    w.write_at(0, data.slice(..ps)).await.unwrap();
    w.abort(true).await.unwrap();

    // A resumed upload whose parts no longer fit the file is discarded.
    let small = payload(ps + 10, 22);
    let w = b
        .begin_write(
            &p,
            WriteOptions { size: Some(small.len() as u64), overwrite: true, resume: Some(fresh), ..Default::default() },
        )
        .await
        .unwrap();
    assert_eq!(w.completed(), vec![0..PART], "first part still fits");
    w.abort(true).await.unwrap();
    let ups = b.list_abandoned_uploads().await.unwrap();
    assert_eq!(ups.len(), 1);
    b.abort_abandoned_upload(&ups[0]).await.unwrap();
    b.abort_abandoned_upload(&ups[0]).await.unwrap(); // idempotent
    assert!(b.list_abandoned_uploads().await.unwrap().is_empty());
    assert!(read_all(&b, &p).await.unwrap() == data, "aborted uploads must not touch the object");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rename_refuses_to_replace_unless_asked() {
    let Some(b) = fake(Some("ren")).await else { return };
    b.mkdir(&VPath::root()).await.unwrap();
    let (one, two) = (payload(500, 1), payload(700, 2));
    put(&b, "a.txt", &one).await;
    let target = put(&b, "b.txt", &two).await;
    assert!(b.capabilities().rename_overwrites, "Storj's MoveObject replaces an existing key");

    let err = b.native_rename(&vp("a.txt"), &vp("b.txt"), false).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::AlreadyExists);
    assert!(read_all(&b, &vp("a.txt")).await.unwrap() == one, "source must be untouched");
    assert!(read_all(&b, &vp("b.txt")).await.unwrap() == two, "target must be untouched");

    let src = b.stat(&vp("a.txt")).await.unwrap();
    b.native_rename(&vp("a.txt"), &vp("b.txt"), true).await.unwrap();
    assert_eq!(b.stat(&vp("a.txt")).await.unwrap_err().kind, ErrorKind::NotFound);
    assert!(read_all(&b, &vp("b.txt")).await.unwrap() == one);
    let moved = b.stat(&vp("b.txt")).await.unwrap();
    assert_eq!(moved.etag, src.etag, "a moved object keeps its identity");
    assert_ne!(moved.etag, target.etag);

    assert_eq!(b.native_rename(&vp("missing"), &vp("c"), false).await.unwrap_err().kind, ErrorKind::NotFound);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn share_links_name_one_existing_file_and_say_when_they_end() {
    let Some(b) = fake(Some("pub")).await else { return };
    b.mkdir(&VPath::root()).await.unwrap();
    put(&b, "a b/c.txt", &payload(10, 1)).await;
    assert!(b.capabilities().share_links && b.capabilities().share_gives_key);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64;
    let link = b.share_link(&vp("a b/c.txt"), 3600).await.unwrap();
    assert!(link.url.ends_with("/pub/a%20b/c.txt"), "{}", link.url);
    assert!((3_599_000..3_660_000).contains(&(link.expires_ms - now)), "{}", link.expires_ms - now);
    assert_eq!(b.share_link(&vp("missing"), 3600).await.unwrap_err().kind, ErrorKind::NotFound);
    assert_eq!(b.share_link(&VPath::root(), 3600).await.unwrap_err().kind, ErrorKind::InvalidPath);
    for secs in [0, u64::MAX] {
        assert_eq!(b.share_link(&vp("a b/c.txt"), secs).await.unwrap_err().kind, ErrorKind::Unsupported);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn renaming_200_objects_transfers_no_object_bytes() {
    let Some(mut cfg) = fake_cfg(None) else { return };
    cfg.max_concurrent_segments = 8;
    let b = StorjBackend::connect(cfg).await.unwrap();
    b.mkdir(&vp("src-bucket")).await.unwrap();
    let data = payload(10_000, 3);
    futures::stream::iter(0..200)
        .for_each_concurrent(16, |i| {
            let (b, data) = (b.clone(), data.clone());
            async move {
                put(&b, &format!("src-bucket/old/sub{}/f{i:03}.bin", i % 5), &data).await;
            }
        })
        .await;
    let before = b.fake_counters().await.unwrap();

    // What the engine does for a folder rename: one move per object. The
    // destination bucket does not exist yet and is created on demand.
    let objects: Vec<Entry> =
        list_all(&b, &vp("src-bucket/old"), true).await.unwrap().into_iter().filter(Entry::is_file).collect();
    assert_eq!(objects.len(), 200);
    futures::stream::iter(objects)
        .for_each_concurrent(16, |e| {
            let b = b.clone();
            async move {
                let rel = e.path.strip_prefix(&vp("src-bucket/old")).unwrap();
                b.native_rename(&e.path, &vp("dst-bucket/new").join_path(&rel), false).await.unwrap();
            }
        })
        .await;

    let after = b.fake_counters().await.unwrap();
    assert_eq!(after["moves"] - before["moves"], 200);
    assert_eq!(after["bytes_uploaded"], before["bytes_uploaded"], "rename uploaded object data");
    assert_eq!(after["bytes_downloaded"], before["bytes_downloaded"], "rename downloaded object data");
    assert_eq!(after["copies"], before["copies"]);

    let moved: Vec<Entry> = list_all(&b, &vp("dst-bucket/new"), true).await.unwrap();
    assert_eq!(moved.iter().filter(|e| e.is_file()).count(), 200);
    assert_eq!(moved.iter().filter(|e| e.is_dir()).count(), 5);
    assert_eq!(list_all(&b, &vp("src-bucket/old"), true).await.unwrap_err().kind, ErrorKind::NotFound);
    assert!(read_all(&b, &vp("dst-bucket/new/sub3/f003.bin")).await.unwrap() == data);
}

/// Command line of a process as the operating system reports it.
fn os_command_line(pid: u32) -> Option<String> {
    let out = if cfg!(windows) {
        let script = format!("(Get-CimInstance Win32_Process -Filter 'ProcessId={pid}').CommandLine");
        Command::new("powershell").args(["-NoProfile", "-NonInteractive", "-Command", &script]).output().ok()?
    } else if let Ok(raw) = std::fs::read(format!("/proc/{pid}/cmdline")) {
        return Some(String::from_utf8_lossy(&raw).replace('\0', " "));
    } else {
        Command::new("ps").args(["-o", "args=", "-p", &pid.to_string()]).output().ok()?
    };
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!s.is_empty()).then_some(s)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn access_grant_is_never_on_the_command_line() {
    let secret = "1SECRETaccessGRANTthatMUSTnotLEAK0123456789";
    let Some(mut cfg) = fake_cfg(Some("argv")) else { return };
    cfg.access_grant = secret.into();
    assert!(!format!("{cfg:?}").contains(secret));
    let b = StorjBackend::connect(cfg).await.unwrap();
    b.mkdir(&VPath::root()).await.unwrap();

    assert_eq!(b.helper_args(), vec!["--fake".to_string()]);
    assert!(!format!("{b:?}").contains(secret));
    assert!(!b.endpoint_id().contains(secret) && !b.display_name().contains(secret));
    let err = b.stat(&vp("missing/object")).await.unwrap_err();
    assert!(!err.message.contains(secret), "{err}");

    let pid = b.helper_pid().await.expect("helper pid");
    match os_command_line(pid) {
        Some(cmd) => {
            assert!(cmd.contains("lsync-storj"), "unexpected command line for pid {pid}: {cmd}");
            assert!(!cmd.contains(secret), "access grant visible in the helper's command line");
        }
        None => eprintln!("note: could not read the OS command line of pid {pid}; checked spawn arguments only"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn malformed_access_grant_is_an_auth_error_from_the_real_code_path() {
    let Some(helper) = helper() else { return };
    let grant = "this-is-not-an-access-grant-0123456789";
    let cfg = StorjConfig {
        access_grant: grant.into(),
        bucket: Some("b".into()),
        helper_path: Some(helper),
        ..Default::default() // not fake: uplink.ParseAccess runs
    };
    let err = StorjBackend::connect(cfg).await.expect_err("a malformed grant must not connect");
    assert_eq!(err.kind, ErrorKind::Auth, "{err}");
    assert!(!err.message.contains(grant), "{err}");
    assert!(!err.is_retryable());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn metadata_folders_and_errors() {
    let Some(b) = fake(Some("misc")).await else { return };
    // Nothing exists yet, not even the bucket.
    assert_eq!(list_all(&b, &VPath::root(), false).await.unwrap_err().kind, ErrorKind::NotFound);
    b.mkdir(&VPath::root()).await.unwrap();
    assert!(list_all(&b, &VPath::root(), false).await.unwrap().is_empty());

    // mtime, content type and user metadata travel in custom metadata.
    let mut o = WriteOptions { overwrite: true, mtime_ms: Some(1_600_000_000_000), ..Default::default() };
    o.content_type = Some("text/plain".into());
    o.metadata.insert("color".into(), "blue".into());
    let e = write_all(&b, &vp("docs/a.txt"), Bytes::from_static(b"hello"), o).await.unwrap();
    let st = b.stat(&vp("docs/a.txt")).await.unwrap();
    assert_eq!(st, e, "finish() and stat() must describe the object identically");
    assert_eq!(st.mtime_ms, Some(1_600_000_000_000));
    assert_eq!(st.content_type.as_deref(), Some("text/plain"));
    assert_eq!(st.metadata.get("color").map(String::as_str), Some("blue"));
    assert_eq!(st.metadata.len(), 1, "internal keys must not show up as user metadata");
    assert!(st.etag.is_some() && st.version_id.is_none());
    let listed = list_all(&b, &vp("docs"), false).await.unwrap();
    assert_eq!(listed, vec![st.clone()], "listing and stat must agree, etag included");

    // set_mtime rewrites metadata only: same object, same etag, rest kept.
    b.set_mtime(&vp("docs/a.txt"), 1_500_000_000_500).await.unwrap();
    let st2 = b.stat(&vp("docs/a.txt")).await.unwrap();
    assert_eq!(st2.mtime_ms, Some(1_500_000_000_500));
    assert_eq!(
        (st2.etag, st2.content_type, st2.metadata),
        (st.etag.clone(), st.content_type.clone(), st.metadata.clone())
    );

    // Rewriting the same bytes gives a new etag (new creation time).
    let again = put(&b, "docs/a.txt", &Bytes::from_static(b"hello")).await;
    assert_ne!(again.etag, st.etag);
    // Without stored mtime the creation time is reported.
    assert!(again.mtime_ms.is_some_and(|m| m > 1_700_000_000_000));

    // Server-side copy honours the pin.
    let stale = VersionPin::from_entry(&st);
    assert_eq!(b.server_copy(&vp("docs/a.txt"), &vp("docs/b.txt"), &stale).await.unwrap_err().kind, ErrorKind::Changed);
    let c = b.server_copy(&vp("docs/a.txt"), &vp("docs/b.txt"), &VersionPin::from_entry(&again)).await.unwrap();
    assert_eq!(c.size, 5);

    // Implied folders and marker folders look the same; empty ones can go.
    b.mkdir(&vp("empty")).await.unwrap();
    assert!(b.stat(&vp("empty")).await.unwrap().is_dir());
    assert!(b.stat(&vp("docs")).await.unwrap().is_dir());
    assert!(list_all(&b, &vp("empty"), false).await.unwrap().is_empty());
    assert_eq!(b.mkdir(&vp("docs/a.txt")).await.unwrap_err().kind, ErrorKind::AlreadyExists);
    assert!(b.delete(&[DeleteItem::dir(vp("docs"))]).await.remove(0).is_err(), "non-empty folder");
    b.delete(&[DeleteItem::dir(vp("empty"))]).await.remove(0).unwrap();
    assert_eq!(b.stat(&vp("empty")).await.unwrap_err().kind, ErrorKind::NotFound);
    assert_eq!(list_all(&b, &vp("empty"), false).await.unwrap_err().kind, ErrorKind::NotFound);

    // A part size below the minimum is raised rather than rejected later.
    let w = b
        .begin_write(&vp("p"), WriteOptions { part_size: Some(10), overwrite: true, ..Default::default() })
        .await
        .unwrap();
    assert_eq!(w.layout(), WriteLayout::Parts { part_size: PART });
    w.abort(false).await.unwrap();
    assert!(b.list_abandoned_uploads().await.unwrap().is_empty());

    b.close().await;
    assert!(b.stat(&vp("docs/a.txt")).await.is_err(), "fake state lives in the helper that was closed");
}

#[tokio::test]
async fn missing_helper_is_reported_clearly() {
    let cfg = StorjConfig {
        access_grant: "secret-grant-value".into(),
        helper_path: Some(PathBuf::from("definitely/not/here/lsync-storj")),
        ..Default::default()
    };
    let err = StorjBackend::connect(cfg).await.unwrap_err();
    assert!(err.message.contains("could not start the Storj helper"), "{err}");
    assert!(!err.message.contains("secret-grant-value"));
}

/// Runs against real Storj when credentials are provided:
/// `LSYNC_TEST_STORJ_ACCESS` (access grant) and `LSYNC_TEST_STORJ_BUCKET`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn real_network() {
    let (Ok(access), Ok(bucket)) = (std::env::var("LSYNC_TEST_STORJ_ACCESS"), std::env::var("LSYNC_TEST_STORJ_BUCKET"))
    else {
        eprintln!("SKIPPED: set LSYNC_TEST_STORJ_ACCESS and LSYNC_TEST_STORJ_BUCKET to test against real Storj");
        return;
    };
    let Some(helper) = helper() else { return };
    let cfg = StorjConfig {
        access_grant: access,
        bucket: Some(bucket),
        helper_path: Some(helper),
        // The real minimum part size, so the suite's large object has
        // several parts without being 128 MiB.
        test_part_size: Some(ls_backend_storj::MIN_PART_SIZE),
        ..Default::default()
    };
    let b = StorjBackend::connect(cfg).await.expect("connect to Storj");
    let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let base = vp(&format!("lsync-test-{}-{nonce}", std::process::id()));
    let result = conformance::run_all(&b, &base).await;
    // Best-effort cleanup of whatever a failed run left behind.
    if let Ok(mut left) = list_all(&b, &base, true).await {
        left.sort_by_key(|e| std::cmp::Reverse(e.path.depth()));
        for e in left {
            let item = if e.is_dir() { DeleteItem::dir(e.path) } else { DeleteItem::file(e.path) };
            let _ = b.delete(&[item]).await;
        }
    }
    for u in b.list_abandoned_uploads().await.unwrap_or_default() {
        if u.path.starts_with(&base) {
            let _ = b.abort_abandoned_upload(&u).await;
        }
    }
    result.expect("conformance suite against real Storj");
}
