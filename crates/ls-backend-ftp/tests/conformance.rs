//! Runs the shared backend conformance suite and FTP-specific checks against
//! an in-process FTP server (libunftp serving a temporary folder).

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use bytes::Bytes;
use futures::StreamExt;
use ls_backend_ftp::{FtpBackend, FtpConfig, FtpSecurity};
use ls_testkit::payload;
use ls_vfs::{
    Backend, ErrorKind, MtimeSupport, ParallelWrite, RenameSupport, VPath, VersionPin, WriteLayout, WriteOptions,
};

struct Server {
    addr: SocketAddr,
    root: PathBuf,
    _dirs: Vec<tempfile::TempDir>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn start_server(tls: bool) -> Server {
    start_server_with(tls, None).await
}

async fn start_server_with(tls: bool, idle_timeout_secs: Option<u64>) -> Server {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let served = root.clone();
    let mut dirs = vec![dir];
    let mut builder =
        libunftp::ServerBuilder::new(Box::new(move || unftp_sbe_fs::Filesystem::new(served.clone()).unwrap()))
            .greeting("Lumiere Sync test server");
    if tls {
        let certs = tempfile::tempdir().unwrap();
        let key = rcgen::generate_simple_self_signed(vec!["localhost".to_string(), "127.0.0.1".to_string()]).unwrap();
        let (cert_file, key_file) = (certs.path().join("cert.pem"), certs.path().join("key.pem"));
        std::fs::write(&cert_file, key.cert.pem()).unwrap();
        std::fs::write(&key_file, key.signing_key.serialize_pem()).unwrap();
        builder = builder.ftps(cert_file, key_file);
        dirs.push(certs);
    }
    if let Some(secs) = idle_timeout_secs {
        builder = builder.idle_session_timeout(secs);
    }
    let server = builder.build().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let _ = server.listen_with_listener(listener).await;
    });
    Server { addr, root, _dirs: dirs, task }
}

fn config(s: &Server, security: FtpSecurity) -> FtpConfig {
    FtpConfig {
        host: "127.0.0.1".into(),
        port: s.addr.port(),
        user: "tester".into(),
        password: "s3cret-pass".into(),
        security,
        accept_invalid_certs: true,
        connect_timeout: Duration::from_secs(10),
        ..Default::default()
    }
}

async fn read_range_all(b: &dyn Backend, p: &VPath, r: std::ops::Range<u64>, pin: &VersionPin) -> Vec<u8> {
    let mut s = b.read_range(p, r, pin).await.unwrap();
    let mut out = Vec::new();
    while let Some(c) = s.next().await {
        out.extend_from_slice(&c.unwrap());
    }
    out
}

fn assert_ftp_caps(b: &FtpBackend) {
    let c = b.capabilities();
    assert_eq!(c.rename, RenameSupport::Atomic);
    assert!(c.range_read, "libunftp advertises REST STREAM");
    assert_eq!(c.parallel_write, ParallelWrite::None);
    assert!(c.real_directories);
    assert!(c.server_copy.is_none());
    assert_eq!(c.max_connections_hint, 4);
    // libunftp has no MFMT.
    assert_eq!(c.set_mtime, MtimeSupport::None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn conformance_plain() {
    let s = start_server(false).await;
    let b = FtpBackend::connect(config(&s, FtpSecurity::Plain)).await.unwrap();
    assert!(!b.is_encrypted());
    assert_eq!(b.display_name(), "ftp://127.0.0.1");
    assert_eq!(b.endpoint_id(), format!("ftp:tester@127.0.0.1:{}", s.addr.port()));
    assert_ftp_caps(&b);
    ls_testkit::conformance::run_all(&b, &VPath::root()).await.unwrap();
    assert_eq!(std::fs::read_dir(&s.root).unwrap().count(), 0, "suite left files on the server");
    b.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn conformance_explicit_tls() {
    let s = start_server(true).await;
    let b = FtpBackend::connect(config(&s, FtpSecurity::ExplicitTls)).await.unwrap();
    assert!(b.is_encrypted());
    assert_eq!(b.display_name(), "ftps://127.0.0.1");
    assert_ftp_caps(&b);
    ls_testkit::conformance::run_all(&b, &VPath::root()).await.unwrap();
    b.close().await;
}

/// The same suite with MLSD/MLST ignored: LIST parsing plus SIZE/MDTM.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn conformance_list_fallback() {
    let s = start_server(false).await;
    let b = FtpBackend::connect_ignoring_features(config(&s, FtpSecurity::Plain), &["MLST", "MLSD"]).await.unwrap();
    ls_testkit::conformance::run_all(&b, &VPath::root()).await.unwrap();
}

/// The suite in a start folder: paths still begin at the top of the server.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn conformance_in_the_start_folder() {
    let s = start_server(false).await;
    std::fs::create_dir_all(s.root.join("data/in here")).unwrap();
    let mut cfg = config(&s, FtpSecurity::Plain);
    cfg.root = "/data/in here/".into();
    let b = FtpBackend::connect(cfg).await.unwrap();
    let start = b.start_folder();
    assert_eq!(start.as_str(), "data/in here");
    ls_vfs::write_all(&b, &start.join("probe.txt").unwrap(), Bytes::from_static(b"hi"), WriteOptions::default())
        .await
        .unwrap();
    assert_eq!(std::fs::read(s.root.join("data/in here/probe.txt")).unwrap(), b"hi");
    std::fs::remove_file(s.root.join("data/in here/probe.txt")).unwrap();
    ls_testkit::conformance::run_all(&b, &start).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn self_signed_certificate_is_rejected_by_default() {
    let s = start_server(true).await;
    let mut cfg = config(&s, FtpSecurity::ExplicitTls);
    cfg.accept_invalid_certs = false;
    // Even with fallback allowed, a bad certificate must not downgrade to plain FTP.
    cfg.allow_plain_fallback = true;
    let err = FtpBackend::connect(cfg).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Untrusted, "{err}");
    assert!(!err.to_string().contains("s3cret-pass"));
}

#[tokio::test(flavor = "multi_thread")]
async fn explicit_tls_refuses_a_server_without_tls() {
    let s = start_server(false).await;
    let cfg = config(&s, FtpSecurity::ExplicitTls);
    assert!(!cfg.allow_plain_fallback);
    let err = FtpBackend::connect(cfg.clone()).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Untrusted, "{err}");
    assert!(!err.to_string().contains("s3cret-pass"));

    // Opting in to the fallback connects, and reports the lack of encryption.
    let b = FtpBackend::connect(FtpConfig { allow_plain_fallback: true, ..cfg }).await.unwrap();
    assert!(!b.is_encrypted());
    assert_eq!(b.display_name(), "ftp://127.0.0.1");
    assert!(b.stat(&VPath::root()).await.unwrap().is_dir());
}

#[tokio::test(flavor = "multi_thread")]
async fn password_is_not_in_debug_output() {
    let s = start_server(false).await;
    let cfg = config(&s, FtpSecurity::Plain);
    assert!(!format!("{cfg:?}").contains("s3cret-pass"));
    let b = FtpBackend::connect(cfg).await.unwrap();
    assert!(!format!("{b:?}").contains("s3cret-pass"));
}

async fn concurrent_ranges(tls: bool) {
    let s = start_server(tls).await;
    const LEN: usize = 5 * 1024 * 1024;
    let data = payload(LEN, 42);
    std::fs::write(s.root.join("big.bin"), &data).unwrap();
    let b =
        FtpBackend::connect(config(&s, if tls { FtpSecurity::ExplicitTls } else { FtpSecurity::Plain })).await.unwrap();
    let p = VPath::parse("big.bin").unwrap();
    let st = b.stat(&p).await.unwrap();
    assert_eq!(st.size, LEN as u64);
    let pin = VersionPin::from_entry(&st);

    // Four segments at once, as the segmented downloader issues them.
    let q = (LEN / 4) as u64;
    let ranges = [0..q, q..2 * q, 2 * q..3 * q, 3 * q..LEN as u64];
    let parts = futures::future::join_all(ranges.iter().cloned().map(|r| read_range_all(&b, &p, r, &pin))).await;
    for (r, part) in ranges.iter().zip(&parts) {
        assert_eq!(part.len() as u64, r.end - r.start);
        assert!(part[..] == data[r.start as usize..r.end as usize], "segment {r:?} differs");
    }

    // Odd, overlapping ranges that stop well before the end of the file, twice
    // over so that connections cut short by the first round are reused.
    for round in 0..2 {
        let odd = [1..2u64, 777..70_001, 1_000_000..1_300_123, (LEN as u64 - 5)..LEN as u64];
        let parts = futures::future::join_all(odd.iter().cloned().map(|r| read_range_all(&b, &p, r, &pin))).await;
        for (r, part) in odd.iter().zip(&parts) {
            assert!(part[..] == data[r.start as usize..r.end as usize], "round {round}: range {r:?} differs");
        }
    }

    // Without a pin, and after all those early stops, whole-file reads still start at 0.
    let whole = read_range_all(&b, &p, 0..LEN as u64, &VersionPin::none()).await;
    assert!(whole[..] == data[..], "whole-file read after ranged reads differs");

    // Ranges that end before the end of the file close the data connection
    // early; the control connections survive that and are reused.
    assert_eq!(b.connections_opened(), 4, "pool should have grown to 4 connections and stayed there");

    // A caller that drops the stream midway must not poison the pool.
    for _ in 0..6 {
        let mut stream = b.read_range(&p, 100..4_000_000, &pin).await.unwrap();
        let first = stream.next().await.unwrap().unwrap();
        assert_eq!(first[0], data[100]);
        drop(stream);
    }
    assert_eq!(read_range_all(&b, &p, 5..15, &pin).await, data[5..15]);

    // An upload on a connection that served ranged reads lands intact.
    let up = VPath::parse("after-ranges.bin").unwrap();
    ls_vfs::write_all(&b, &up, data.slice(..100_000), WriteOptions::default()).await.unwrap();
    assert!(std::fs::read(s.root.join("after-ranges.bin")).unwrap() == data[..100_000]);

    // A stale pin is noticed.
    std::fs::write(s.root.join("big.bin"), &data[..1000]).unwrap();
    let err = b.read_range(&p, 0..10, &pin).await.err().unwrap();
    assert_eq!(err.kind, ErrorKind::Changed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn four_concurrent_ranges_of_a_5mib_file() {
    concurrent_ranges(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn four_concurrent_ranges_of_a_5mib_file_over_tls() {
    concurrent_ranges(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resumed_upload_produces_the_right_bytes() {
    let s = start_server(false).await;
    let b = FtpBackend::connect(config(&s, FtpSecurity::Plain)).await.unwrap();
    let data = payload(700_000, 7);
    let half = data.len() / 2;
    let p = VPath::parse("resume me.bin").unwrap();
    let opts = || WriteOptions {
        size: Some(data.len() as u64),
        overwrite: true,
        mtime_ms: Some(1_600_000_000_000),
        ..Default::default()
    };

    let w = b.begin_write(&p, opts()).await.unwrap();
    assert_eq!(w.layout(), WriteLayout::Sequential { start: 0 });
    w.write_at(0, data.slice(..half)).await.unwrap();
    // Out-of-order writes are refused rather than silently misplaced.
    assert!(w.write_at(0, data.slice(..10)).await.is_err());
    w.sync().await.unwrap();
    let state = w.resume_state().expect("FTP uploads are resumable");
    w.abort(true).await.unwrap();

    // The partial file sits next to the target under a .lspart name (SAFE-1).
    let names: Vec<String> =
        std::fs::read_dir(&s.root).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    assert_eq!(names.len(), 1, "{names:?}");
    assert!(names[0].starts_with("resume me.bin.") && names[0].ends_with(".lspart"), "{names:?}");
    assert_eq!(std::fs::metadata(s.root.join(&names[0])).unwrap().len(), half as u64);
    assert_eq!(state["temp"], names[0].as_str());

    let w = b.begin_write(&p, WriteOptions { resume: Some(state), ..opts() }).await.unwrap();
    assert_eq!(w.layout(), WriteLayout::Sequential { start: half as u64 });
    assert_eq!(w.completed(), vec![0..half as u64]);
    w.write_at(half as u64, data.slice(half..)).await.unwrap();
    let e = w.finish().await.unwrap();
    assert_eq!((e.path.clone(), e.size), (p.clone(), data.len() as u64));

    assert!(std::fs::read(s.root.join("resume me.bin")).unwrap() == data[..]);
    assert_eq!(std::fs::read_dir(&s.root).unwrap().count(), 1, "temp file left behind");

    // A resume state whose partial file is gone starts over at 0.
    let w = b.begin_write(&p, opts()).await.unwrap();
    let state = w.resume_state().unwrap();
    w.abort(false).await.unwrap();
    let w = b.begin_write(&p, WriteOptions { resume: Some(state), ..opts() }).await.unwrap();
    assert_eq!(w.layout(), WriteLayout::Sequential { start: 0 });
    w.abort(false).await.unwrap();
    assert_eq!(std::fs::read_dir(&s.root).unwrap().count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn direct_writes_and_many_small_files() {
    let s = start_server(false).await;
    let b = FtpBackend::connect(config(&s, FtpSecurity::Plain)).await.unwrap();

    // Direct write: the bytes appear under the final name while uploading.
    let p = VPath::parse("direct.bin").unwrap();
    let data = payload(200_000, 9);
    let w = b.begin_write(&p, WriteOptions { direct: true, overwrite: true, ..Default::default() }).await.unwrap();
    w.write_at(0, data.slice(..150_000)).await.unwrap();
    w.sync().await.unwrap();
    // The bytes have left; the server creates the file when it gets to it.
    let mut names: Vec<String> = vec![];
    for _ in 0..500 {
        names = std::fs::read_dir(&s.root)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        if !names.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(names, ["direct.bin"]);
    w.write_at(150_000, data.slice(150_000..)).await.unwrap();
    assert_eq!(w.finish().await.unwrap().size, 200_000);
    assert!(std::fs::read(s.root.join("direct.bin")).unwrap() == data[..]);

    // More concurrent small uploads than connections: all wait their turn (XFER-14).
    b.mkdir(&VPath::parse("many/deep/er").unwrap()).await.unwrap();
    let uploads = (0..24).map(|i| {
        let b = b.clone();
        async move {
            let p = VPath::parse(&format!("many/deep/er/file {i}.txt")).unwrap();
            ls_vfs::write_all(&b, &p, payload(1000 + i, i as u64), WriteOptions::default()).await.map(|e| e.size)
        }
    });
    let sizes = futures::future::join_all(uploads).await;
    for (i, r) in sizes.into_iter().enumerate() {
        assert_eq!(r.unwrap(), 1000 + i as u64);
    }
    let listed = ls_vfs::list_all(&b, &VPath::parse("many").unwrap(), true).await.unwrap();
    assert_eq!(listed.iter().filter(|e| e.is_file()).count(), 24);
    assert_eq!(listed.iter().filter(|e| e.is_dir()).count(), 2);
    for i in [0usize, 23] {
        let got = std::fs::read(s.root.join(format!("many/deep/er/file {i}.txt"))).unwrap();
        assert!(got == payload(1000 + i, i as u64)[..]);
    }

    // Errors carry the right kind.
    let missing = VPath::parse("nope/nothing.bin").unwrap();
    assert_eq!(b.stat(&missing).await.unwrap_err().kind, ErrorKind::NotFound);
    assert_eq!(b.read_range(&missing, 0..1, &VersionPin::none()).await.err().unwrap().kind, ErrorKind::NotFound);
    assert_eq!(
        b.native_rename(&missing, &VPath::parse("x").unwrap(), true).await.unwrap_err().kind,
        ErrorKind::NotFound
    );
    let del = b.delete(&[ls_vfs::DeleteItem::file(missing.clone())]).await;
    assert_eq!(del[0].as_ref().unwrap_err().kind, ErrorKind::NotFound);
    assert_eq!(b.set_mtime(&p, 1_500_000_000_000).await.unwrap_err().kind, ErrorKind::Unsupported);
    assert!(b.stat(&VPath::parse("bad\r\nDELE direct.bin").unwrap()).await.is_err());
    assert!(s.root.join("direct.bin").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pool_reuses_connections_and_replaces_dead_ones() {
    let s = start_server_with(false, Some(1)).await;
    std::fs::write(s.root.join("a.txt"), b"hello world").unwrap();
    let b = FtpBackend::connect(config(&s, FtpSecurity::Plain)).await.unwrap();
    let p = VPath::parse("a.txt").unwrap();

    // Sequential work stays on the one connection made by `connect`.
    for _ in 0..5 {
        assert_eq!(b.stat(&p).await.unwrap().size, 11);
        assert_eq!(ls_vfs::read_all(&b, &p).await.unwrap(), b"hello world");
        assert_eq!(read_range_all(&b, &p, 2..5, &VersionPin::none()).await, b"llo");
        assert_eq!(ls_vfs::list_all(&b, &VPath::root(), false).await.unwrap().len(), 1);
    }
    assert_eq!(b.connections_opened(), 1);

    // The server hangs up on idle sessions after a second. The next call
    // notices the dead connection and transparently opens a new one.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(b.stat(&p).await.unwrap().size, 11);
    assert_eq!(b.connections_opened(), 2);
    assert_eq!(ls_vfs::read_all(&b, &p).await.unwrap(), b"hello world");
    assert_eq!(b.connections_opened(), 2);
}
