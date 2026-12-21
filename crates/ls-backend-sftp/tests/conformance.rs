//! The backend against an in-process SFTP server (see `support`).

mod support;

use futures::StreamExt;
use ls_backend_sftp::{HostKeyPolicy, SftpAuth, SftpBackend, SftpConfig};
use ls_testkit::{conformance, payload};
use ls_vfs::{
    Backend, DeleteItem, ErrorKind, ParallelWrite, RenameSupport, VPath, VersionPin, WriteLayout, WriteOptions,
};
use russh::keys::ssh_key::PublicKey;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use support::{LatencyProxy, ServerOptions, TestServer};

const HOST: &str = "127.0.0.1";

fn vp(s: &str) -> VPath {
    VPath::parse(s).unwrap()
}

fn known_hosts_line(port: u16, key: &PublicKey) -> String {
    format!("[{HOST}]:{port} {}\n", key.to_openssh().unwrap())
}

/// A known_hosts file that already trusts `server`.
fn trusting(dir: &Path, server: &TestServer) -> PathBuf {
    let path = dir.join("known_hosts");
    std::fs::write(&path, known_hosts_line(server.port, &server.public_key())).unwrap();
    path
}

fn config(port: u16, auth: SftpAuth, known_hosts: PathBuf) -> SftpConfig {
    let mut cfg = SftpConfig::new(HOST, support::USER, auth);
    cfg.port = port;
    cfg.known_hosts = Some(known_hosts);
    cfg.root = "/".into();
    cfg.connect_timeout = Duration::from_secs(10);
    cfg
}

fn password() -> SftpAuth {
    SftpAuth::Password(support::PASSWORD.into())
}

/// Server + backend with password login and strict host-key checking.
async fn pair(opts: ServerOptions) -> (TestServer, SftpBackend, tempfile::TempDir) {
    let server = TestServer::start(opts).await;
    let dir = tempfile::tempdir().unwrap();
    let backend = SftpBackend::connect(config(server.port, password(), trusting(dir.path(), &server))).await.unwrap();
    (server, backend, dir)
}

async fn read_range(b: &SftpBackend, p: &VPath, r: std::ops::Range<u64>) -> Vec<u8> {
    let mut s = b.read_range(p, r, &VersionPin::none()).await.unwrap();
    let mut out = Vec::new();
    while let Some(c) = s.next().await {
        out.extend_from_slice(&c.unwrap());
    }
    out
}

// ------------------------------------------------------------ conformance

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn conformance_with_password() {
    let (server, backend, _dir) = pair(ServerOptions::default()).await;
    let caps = backend.capabilities();
    assert_eq!(caps.rename, RenameSupport::Atomic);
    assert!(caps.range_read && caps.real_directories && caps.server_copy.is_some());
    assert_eq!(caps.parallel_write, ParallelWrite::Offset);
    assert_eq!(caps.max_connections_hint, 4);
    assert_eq!(backend.endpoint_id(), format!("sftp:{}@{HOST}:{}", support::USER, server.port));
    assert_eq!(backend.display_name(), format!("sftp://{HOST}:{}", server.port));

    conformance::run_all(&backend, &VPath::root()).await.unwrap();

    // The suite must have gone through the extensions, not the fallbacks.
    let s = &server.stats;
    assert!(s.limits_queries.load(Ordering::Relaxed) >= 1, "limits@openssh.com was not queried");
    assert!(s.posix_renames.load(Ordering::Relaxed) >= 1, "posix-rename@openssh.com was not used");
    assert!(s.fsyncs.load(Ordering::Relaxed) >= 1, "fsync@openssh.com was not used");
    assert_eq!(s.copies.load(Ordering::Relaxed), 1, "copy-data was not used");
    assert!(s.largest_write.load(Ordering::Relaxed) <= support::MAX_RW);
    assert!(s.largest_read_request.load(Ordering::Relaxed) <= support::MAX_RW);
    // Requests of the announced size were used, not the 32 KiB default.
    assert!(s.largest_write.load(Ordering::Relaxed) > 32 * 1024);
    backend.close().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(s.open_handles.load(Ordering::SeqCst), 0, "file handles leaked");
    assert_eq!(std::fs::read_dir(server.root()).unwrap().count(), 0, "suite left files behind");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn conformance_with_ed25519_key_file() {
    let key = support::new_key();
    let server =
        TestServer::start(ServerOptions { authorized_key: Some(key.public_key().clone()), ..Default::default() }).await;
    let dir = tempfile::tempdir().unwrap();
    let key_path = support::write_key_file(dir.path(), "id_ed25519", &key, None);
    let mut cfg =
        config(server.port, SftpAuth::KeyFile { path: key_path, passphrase: None }, trusting(dir.path(), &server));
    // "" = the server's default folder, which this server reports as "/".
    cfg.root = String::new();
    let backend = SftpBackend::connect(cfg).await.unwrap();
    assert!(backend.start_folder().is_root());
    conformance::run_all(&backend, &VPath::root()).await.unwrap();
}

/// No extensions at all and a server that answers reads in small pieces:
/// plain rename with remove-then-rename, no fsync, 32 KiB requests.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn conformance_without_extensions() {
    let opts = ServerOptions {
        limits: false,
        posix_rename: false,
        fsync: false,
        copy_data: false,
        short_reads: Some(10_000),
        ..Default::default()
    };
    let (server, backend, _dir) = pair(opts).await;
    assert!(backend.capabilities().server_copy.is_none());
    conformance::run_all(&backend, &VPath::root()).await.unwrap();
    let s = &server.stats;
    assert_eq!(
        s.posix_renames.load(Ordering::Relaxed) + s.fsyncs.load(Ordering::Relaxed) + s.copies.load(Ordering::Relaxed),
        0
    );
    assert!(s.plain_renames.load(Ordering::Relaxed) >= 1);
    assert_eq!(s.largest_write.load(Ordering::Relaxed), 32 * 1024);
    assert_eq!(s.largest_read_request.load(Ordering::Relaxed), 32 * 1024);
    let e = backend.server_copy(&vp("a"), &vp("b"), &VersionPin::none()).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::Unsupported);

    // The remove-then-rename fallback must never delete a target when the source is missing.
    std::fs::write(server.root().join("victim"), b"keep me").unwrap();
    assert!(backend.native_rename(&vp("ghost"), &vp("victim"), true).await.is_err());
    assert_eq!(std::fs::read(server.root().join("victim")).unwrap(), b"keep me");
    // With a source it replaces the target.
    std::fs::write(server.root().join("fresh"), b"new").unwrap();
    backend.native_rename(&vp("fresh"), &vp("victim"), true).await.unwrap();
    assert_eq!(std::fs::read(server.root().join("victim")).unwrap(), b"new");
    assert!(!server.root().join("fresh").exists());
}

/// Paths start at the top of the server. The home folder, or the folder asked for, is only shown first.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn paths_start_at_the_top_and_the_start_folder_is_shown_first() {
    let server = TestServer::start(ServerOptions { home: "/home/me".into(), ..Default::default() }).await;
    std::fs::create_dir_all(server.root().join("home/me/work")).unwrap();
    std::fs::create_dir_all(server.root().join("srv")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    for (root, start) in [("", "home/me"), ("work", "home/me/work"), ("/srv/", "srv"), ("/", "")] {
        let mut cfg = config(server.port, password(), trusting(dir.path(), &server));
        cfg.root = root.into();
        let b = SftpBackend::connect(cfg).await.unwrap();
        assert_eq!(b.start_folder(), vp(start), "{root:?}");
        assert!(b.stat(&vp("srv")).await.unwrap().is_dir());
        b.mkdir(&vp("home/me/work/x")).await.unwrap();
        assert!(server.root().join("home/me/work/x").is_dir());
        if root.is_empty() {
            conformance::run_all(&b, &vp("home/me/work/x")).await.unwrap();
            std::fs::create_dir_all(server.root().join("home/me/work")).unwrap();
        }
    }
}

// --------------------------------------------------------- authentication

#[tokio::test]
async fn wrong_password_is_an_auth_error_without_the_secret() {
    let server = TestServer::start(ServerOptions::default()).await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(server.port, SftpAuth::Password("hunter2-secret".into()), trusting(dir.path(), &server));
    assert!(!format!("{cfg:?}").contains("hunter2-secret"), "Debug output leaks the password");
    let e = SftpBackend::connect(cfg).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::Auth, "{e}");
    assert!(!e.to_string().contains("hunter2-secret"));
}

#[tokio::test]
async fn encrypted_key_file_needs_the_right_passphrase() {
    let key = support::new_key();
    let server =
        TestServer::start(ServerOptions { authorized_key: Some(key.public_key().clone()), ..Default::default() }).await;
    let dir = tempfile::tempdir().unwrap();
    let path = support::write_key_file(dir.path(), "id_enc", &key, Some("open sesame"));
    let kh = trusting(dir.path(), &server);

    let auth = SftpAuth::KeyFile { path: path.clone(), passphrase: Some("open sesame".into()) };
    assert!(!format!("{auth:?}").contains("open sesame"), "Debug output leaks the passphrase");
    let backend = SftpBackend::connect(config(server.port, auth, kh.clone())).await.unwrap();
    backend.mkdir(&vp("made-with-key")).await.unwrap();
    assert!(server.root().join("made-with-key").is_dir());

    let wrong = SftpAuth::KeyFile { path: path.clone(), passphrase: Some("not-the-phrase".into()) };
    let e = SftpBackend::connect(config(server.port, wrong, kh.clone())).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::Auth, "{e}");
    assert!(!e.to_string().contains("not-the-phrase"));

    let none = SftpAuth::KeyFile { path, passphrase: None };
    let e = SftpBackend::connect(config(server.port, none, kh.clone())).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::Auth, "{e}");

    // A key the server does not know.
    let other = support::write_key_file(dir.path(), "id_other", &support::new_key(), None);
    let e = SftpBackend::connect(config(server.port, SftpAuth::KeyFile { path: other, passphrase: None }, kh.clone()))
        .await
        .unwrap_err();
    assert_eq!(e.kind, ErrorKind::Auth, "{e}");

    let missing = SftpAuth::KeyFile { path: dir.path().join("no-such-key"), passphrase: None };
    let e = SftpBackend::connect(config(server.port, missing, kh)).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::NotFound, "{e}");
}

/// PuTTY `.ppk` files (version 3), plain and encrypted. The key pair is the
/// public test vector `id_ed25519.ppk` / `id_ed25519_enc.ppk` (passphrase
/// "123") from the `ssh-key` crate's test suite.
#[tokio::test]
async fn putty_ppk_key_files() {
    const PUBLIC: &str = "AAAAC3NzaC1lZDI1NTE5AAAAILM+rvN+ot98qgEN796jTiQfZfG1KaT0PtFDJ/XFSqti";
    const PLAIN: &str = "PuTTY-User-Key-File-3: ssh-ed25519\nEncryption: none\nComment: user@example.com\nPublic-Lines: 2\n\
AAAAC3NzaC1lZDI1NTE5AAAAILM+rvN+ot98qgEN796jTiQfZfG1KaT0PtFDJ/XF\nSqti\nPrivate-Lines: 1\n\
AAAAILYGwiLRDBba4WxwpNRRc0cuxhfgXGVpINJuVsCPtZHt\n\
Private-MAC: 94140d0344fad6aa1bf7b71e9c93db11ccac8a232f8a51e11c024869d608c82d\n";
    const ENCRYPTED: &str = "PuTTY-User-Key-File-3: ssh-ed25519\nEncryption: aes256-cbc\nComment: user@example.com\nPublic-Lines: 2\n\
AAAAC3NzaC1lZDI1NTE5AAAAILM+rvN+ot98qgEN796jTiQfZfG1KaT0PtFDJ/XF\nSqti\nKey-Derivation: Argon2id\nArgon2-Memory: 8192\n\
Argon2-Passes: 34\nArgon2-Parallelism: 1\nArgon2-Salt: 63d1d43f7bf7700720496646a2f5ec17\nPrivate-Lines: 1\n\
DyWtExZ3dxFutnb12tIwXBC6kWdozrvP+r6faHKBGDb4+qEar9XBiC0BmGySMHUi\n\
Private-MAC: 52fd00d4ef47ebc506e4e709486c0c6bc0606e24fe2c6cb1b3d168f4da238a66\n";

    let authorized = russh::keys::parse_public_key_base64(PUBLIC).unwrap();
    let server = TestServer::start(ServerOptions { authorized_key: Some(authorized), ..Default::default() }).await;
    let dir = tempfile::tempdir().unwrap();
    let kh = trusting(dir.path(), &server);
    for (name, text, passphrase) in [("plain.ppk", PLAIN, None), ("enc.ppk", ENCRYPTED, Some("123".to_string()))] {
        let path = dir.path().join(name);
        std::fs::write(&path, text).unwrap();
        let backend = SftpBackend::connect(config(server.port, SftpAuth::KeyFile { path, passphrase }, kh.clone()))
            .await
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        backend.mkdir(&vp(name)).await.unwrap();
        assert!(server.root().join(name).is_dir());
    }
}

#[tokio::test]
async fn keyboard_interactive_login() {
    let server = TestServer::start(ServerOptions::default()).await;
    let dir = tempfile::tempdir().unwrap();
    let kh = trusting(dir.path(), &server);
    let asked = Arc::new(std::sync::Mutex::new(Vec::<(String, bool)>::new()));

    let seen = asked.clone();
    let good = SftpAuth::KeyboardInteractive(Arc::new(move |prompt, echo| {
        seen.lock().unwrap().push((prompt.to_string(), echo));
        Some(support::KBD_CODE.to_string())
    }));
    let backend = SftpBackend::connect(config(server.port, good, kh.clone())).await.unwrap();
    backend.mkdir(&vp("kbd")).await.unwrap();
    // One prompt per SSH connection; only one connection was needed.
    assert_eq!(*asked.lock().unwrap(), vec![(support::KBD_PROMPT.to_string(), false)]);

    let bad = SftpAuth::KeyboardInteractive(Arc::new(|_, _| Some("000000".into())));
    let e = SftpBackend::connect(config(server.port, bad, kh.clone())).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::Auth, "{e}");

    let cancel = SftpAuth::KeyboardInteractive(Arc::new(|_, _| None));
    let e = SftpBackend::connect(config(server.port, cancel, kh)).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::Cancelled, "{e}");
}

/// The agent path can only be exercised against a real agent. Without one the
/// login must fail cleanly as an authentication error (and quickly).
#[tokio::test]
async fn agent_login_fails_cleanly_when_no_key_is_accepted() {
    let server = TestServer::start(ServerOptions::default()).await;
    let dir = tempfile::tempdir().unwrap();
    let started = Instant::now();
    let e =
        SftpBackend::connect(config(server.port, SftpAuth::Agent, trusting(dir.path(), &server))).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::Auth, "{e}");
    assert!(started.elapsed() < Duration::from_secs(20));
}

// -------------------------------------------------------------- host keys

#[tokio::test]
async fn changed_host_key_is_rejected_and_never_asked_about() {
    let server = TestServer::start(ServerOptions::default()).await;
    let dir = tempfile::tempdir().unwrap();
    let kh = dir.path().join("known_hosts");
    // The file records a different key for this very host and port.
    let recorded = known_hosts_line(server.port, support::new_key().public_key());
    std::fs::write(&kh, &recorded).unwrap();

    let asked = Arc::new(AtomicUsize::new(0));
    let counter = asked.clone();
    let policies = [
        HostKeyPolicy::Strict,
        HostKeyPolicy::AskUnknown(Arc::new(move |_, _, _| {
            counter.fetch_add(1, Ordering::SeqCst);
            true
        })),
    ];
    for policy in policies {
        let mut cfg = config(server.port, password(), kh.clone());
        cfg.host_key_policy = policy;
        let e = SftpBackend::connect(cfg).await.unwrap_err();
        assert_eq!(e.kind, ErrorKind::Untrusted, "{e}");
        assert!(e.to_string().contains("HAS CHANGED"), "message should say the key changed: {e}");
        assert!(e.to_string().contains("SHA256:"), "message should show the new fingerprint: {e}");
    }
    assert_eq!(asked.load(Ordering::SeqCst), 0, "a changed key must not be offered for acceptance");
    assert_eq!(std::fs::read_to_string(&kh).unwrap(), recorded, "known_hosts must not be touched");
}

#[tokio::test]
async fn unknown_host_is_rejected_under_strict() {
    let server = TestServer::start(ServerOptions::default()).await;
    let dir = tempfile::tempdir().unwrap();
    let kh = dir.path().join("known_hosts");
    // Missing file, then a file that knows only other hosts and ports.
    let e = SftpBackend::connect(config(server.port, password(), kh.clone())).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::Untrusted, "{e}");
    assert!(!kh.exists(), "Strict must not create known_hosts");
    let other = format!(
        "{HOST} {}\nexample.org {}\n",
        server.public_key().to_openssh().unwrap(),
        server.public_key().to_openssh().unwrap()
    );
    std::fs::write(&kh, &other).unwrap();
    let e = SftpBackend::connect(config(server.port, password(), kh.clone())).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::Untrusted, "{e}");
    assert_eq!(std::fs::read_to_string(&kh).unwrap(), other);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ask_unknown_records_the_key_and_later_connections_are_silent() {
    let server = TestServer::start(ServerOptions::default()).await;
    let dir = tempfile::tempdir().unwrap();
    let kh = dir.path().join("ssh").join("known_hosts");
    let asked = Arc::new(std::sync::Mutex::new(Vec::<(String, String, String)>::new()));
    let ask = |answer: bool| {
        let asked = asked.clone();
        HostKeyPolicy::AskUnknown(Arc::new(move |host, kind, fp| {
            asked.lock().unwrap().push((host.to_string(), kind.to_string(), fp.to_string()));
            answer
        }))
    };

    // Declined: no connection, nothing recorded.
    let mut cfg = config(server.port, password(), kh.clone());
    cfg.host_key_policy = ask(false);
    let e = SftpBackend::connect(cfg).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::Untrusted, "{e}");
    assert!(!kh.exists());
    assert_eq!(asked.lock().unwrap().len(), 1);

    // Accepted: asked once, even though four connections get opened.
    let mut cfg = config(server.port, password(), kh.clone());
    cfg.host_key_policy = ask(true);
    let backend = SftpBackend::connect(cfg).await.unwrap();
    let data = payload(64 * 1024, 7);
    let w = backend.begin_write(&vp("f"), WriteOptions { overwrite: true, ..Default::default() }).await.unwrap();
    let jobs = (0..8u64).map(|i| w.write_at(i * 8192, data.slice((i as usize * 8192)..((i as usize + 1) * 8192))));
    for r in futures::future::join_all(jobs).await {
        r.unwrap();
    }
    w.finish().await.unwrap();
    assert_eq!(backend.open_connections(), 4);
    {
        let asked = asked.lock().unwrap();
        assert_eq!(asked.len(), 2, "the user must be asked once per host, not per connection");
        let (host, kind, fp) = &asked[1];
        assert_eq!(host, &format!("[{HOST}]:{}", server.port));
        assert_eq!(kind, "ssh-ed25519");
        assert_eq!(fp, &server.public_key().fingerprint(russh::keys::HashAlg::Sha256).to_string());
        assert!(fp.starts_with("SHA256:"));
    }
    let recorded = std::fs::read_to_string(&kh).unwrap();
    assert_eq!(recorded, known_hosts_line(server.port, &server.public_key()));

    // Second connection: the key is known now, nobody is asked, Strict is satisfied too.
    let mut cfg = config(server.port, password(), kh.clone());
    cfg.host_key_policy = ask(true);
    SftpBackend::connect(cfg).await.unwrap();
    SftpBackend::connect(config(server.port, password(), kh.clone())).await.unwrap();
    assert_eq!(asked.lock().unwrap().len(), 2);
    assert_eq!(std::fs::read_to_string(&kh).unwrap(), recorded, "the key must be recorded once");
}

// ------------------------------------------------------------ parallelism

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn twenty_mib_written_by_eight_tasks_at_shuffled_offsets() {
    const LEN: usize = 20 << 20;
    const PIECE: usize = 777_777;
    let (server, backend, _dir) = pair(ServerOptions::default()).await;
    let data = payload(LEN, 42);
    let p = vp("big.bin");

    // Shuffle the pieces deterministically, then deal them to 8 tasks.
    let mut pieces: Vec<(usize, usize)> = (0..LEN).step_by(PIECE).map(|s| (s, (s + PIECE).min(LEN))).collect();
    let mut x = 0x2545F4914F6CDD1Du64;
    for i in (1..pieces.len()).rev() {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        pieces.swap(i, (x % (i as u64 + 1)) as usize);
    }
    assert_ne!(pieces[0].0, 0, "pieces should not start in order");

    let w: Arc<Box<dyn ls_vfs::PartWriter>> = Arc::new(
        backend
            .begin_write(
                &p,
                WriteOptions {
                    size: Some(LEN as u64),
                    overwrite: true,
                    mtime_ms: Some(1_700_000_000_000),
                    ..Default::default()
                },
            )
            .await
            .unwrap(),
    );
    assert_eq!(w.layout(), WriteLayout::Offset);
    let mut tasks = Vec::new();
    for t in 0..8 {
        let mine: Vec<(usize, usize)> = pieces.iter().copied().skip(t).step_by(8).collect();
        let (w, data) = (w.clone(), data.clone());
        tasks.push(tokio::spawn(async move {
            for (s, e) in mine {
                w.write_at(s as u64, data.slice(s..e)).await.unwrap();
            }
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
    w.sync().await.unwrap();
    let w = Arc::try_unwrap(w).ok().expect("all tasks are done");
    let entry = w.finish().await.unwrap();
    assert_eq!(entry.size, LEN as u64);
    assert_eq!(entry.mtime_ms, Some(1_700_000_000_000));

    // Identical on the server's disk and when read back through the backend.
    assert!(std::fs::read(server.root().join("big.bin")).unwrap() == data[..], "file on disk differs");
    assert!(ls_vfs::read_all(&backend, &p).await.unwrap() == data[..], "read back differs");
    assert_eq!(std::fs::read_dir(server.root()).unwrap().count(), 1, "the partial file must be gone");

    // The work was spread over the whole pool (XFER-12).
    assert_eq!(backend.open_connections(), 4);
    assert_eq!(server.stats.sessions_that_wrote(), 4, "{:?}", server.stats.written.lock().unwrap());
    let written = server.stats.written.lock().unwrap().clone();
    assert_eq!(written.values().sum::<u64>(), LEN as u64);
    assert!(written.values().all(|b| *b >= (LEN as u64) / 16), "badly unbalanced: {written:?}");
    assert!(server.stats.fsyncs.load(Ordering::Relaxed) >= 4, "sync() must flush every connection's handle");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn eight_concurrent_range_reads() {
    const LEN: usize = 8 << 20;
    // Short reads on top: every 255 KiB request is answered in 60 KiB pieces.
    let (server, backend, _dir) = pair(ServerOptions { short_reads: Some(60_000), ..Default::default() }).await;
    let data = payload(LEN, 9);
    std::fs::write(server.root().join("src.bin"), &data).unwrap();
    let p = vp("src.bin");
    let pin = VersionPin::from_entry(&backend.stat(&p).await.unwrap());

    // Eight uneven ranges that together cover the file.
    let cuts = [0usize, 1, 700_001, 2_000_000, 2_000_100, 4_194_304, 5_555_555, 8_000_000, LEN];
    let mut tasks = Vec::new();
    for win in cuts.windows(2) {
        let (s, e) = (win[0], win[1]);
        let (backend, p, pin) = (backend.clone(), p.clone(), pin.clone());
        tasks.push(tokio::spawn(async move {
            let mut stream = backend.read_range(&p, s as u64..e as u64, &pin).await.unwrap();
            let mut out = Vec::with_capacity(e - s);
            while let Some(chunk) = stream.next().await {
                out.extend_from_slice(&chunk.unwrap());
            }
            (s, e, out)
        }));
    }
    for t in tasks {
        let (s, e, got) = t.await.unwrap();
        assert!(got == data[s..e], "range {s}..{e} differs (got {} bytes)", got.len());
    }
    assert_eq!(backend.open_connections(), 4);
    assert_eq!(server.stats.sessions_that_read(), 4, "{:?}", server.stats.read.lock().unwrap());

    // Ranges are clamped at the end of the file; a range past it is empty.
    assert!(read_range(&backend, &p, (LEN as u64 - 10)..(LEN as u64 + 1000)).await == data[LEN - 10..]);
    assert!(read_range(&backend, &p, (LEN as u64 + 5)..(LEN as u64 + 50)).await.is_empty());
    assert!(read_range(&backend, &p, 100..100).await.is_empty());

    // A stream dropped half way gives its handle back.
    let mut stream = backend.read_range(&p, 0..LEN as u64, &pin).await.unwrap();
    stream.next().await.unwrap().unwrap();
    drop(stream);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(server.stats.open_handles.load(Ordering::SeqCst), 0, "dropped stream leaked its handle");
}

/// With 20 ms of latency each way, one request per round trip would need
/// 128 × 40 ms ≈ 5 s per direction for 4 MiB in 32 KiB requests.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn requests_are_pipelined_over_a_slow_link() {
    const LEN: usize = 4 << 20;
    const ONE_WAY: Duration = Duration::from_millis(20);
    let unpipelined = Duration::from_millis(40) * (LEN / (32 * 1024)) as u32;
    // No limits extension: 32 KiB requests.
    let server = TestServer::start(ServerOptions { limits: false, ..Default::default() }).await;
    let proxy = LatencyProxy::start(server.port, ONE_WAY).await;
    let dir = tempfile::tempdir().unwrap();
    let kh = dir.path().join("known_hosts");
    std::fs::write(&kh, known_hosts_line(proxy.port, &server.public_key())).unwrap();
    let mut cfg = config(proxy.port, password(), kh);
    cfg.max_connections = 1;
    let backend = SftpBackend::connect(cfg).await.unwrap();
    let data = payload(LEN, 5);
    let p = vp("slow.bin");

    let w = backend.begin_write(&p, WriteOptions { overwrite: true, ..Default::default() }).await.unwrap();
    let started = Instant::now();
    w.write_at(0, data.clone()).await.unwrap();
    let upload = started.elapsed();
    w.finish().await.unwrap();

    let started = Instant::now();
    let got = read_range(&backend, &p, 0..LEN as u64).await;
    let download = started.elapsed();
    assert!(got == data[..]);
    assert_eq!(backend.open_connections(), 1);
    assert_eq!(server.stats.largest_write.load(Ordering::Relaxed), 32 * 1024);

    println!("unpipelined would take {unpipelined:?}; upload {upload:?}, download {download:?}");
    assert!(upload < unpipelined / 3, "upload took {upload:?}: requests are not pipelined");
    assert!(download < unpipelined / 3, "download took {download:?}: requests are not pipelined");
}

// --------------------------------------------------------------- recovery

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reconnects_after_the_server_drops_the_connection() {
    let (server, backend, _dir) = pair(ServerOptions::default()).await;
    let p = vp("keep.bin");
    let data = payload(200_000, 3);
    ls_vfs::write_all(&backend, &p, data.clone(), WriteOptions { overwrite: true, ..Default::default() })
        .await
        .unwrap();
    assert_eq!(backend.connections_opened(), 1);

    server.drop_connections();
    tokio::time::sleep(Duration::from_millis(100)).await;

    // `stat` hides the broken connection: it retries once on a fresh one.
    let e = backend.stat(&p).await.expect("stat must recover by reconnecting");
    assert_eq!(e.size, 200_000);
    assert_eq!(backend.connections_opened(), 2, "the dead connection must have been replaced");
    assert_eq!(backend.open_connections(), 1);
    assert!(ls_vfs::read_all(&backend, &p).await.unwrap() == data[..]);

    // A drop in the middle of a write surfaces as a retryable error; the same
    // writer then continues on a new connection and nothing is lost.
    let big = payload(3 << 20, 4);
    let q = vp("after-drop.bin");
    let w = backend.begin_write(&q, WriteOptions { overwrite: true, ..Default::default() }).await.unwrap();
    w.write_at(0, big.slice(..1 << 20)).await.unwrap();
    server.drop_connections();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut failures = 0;
    loop {
        match w.write_at(1 << 20, big.slice(1 << 20..)).await {
            Ok(()) => break,
            Err(e) => {
                assert!(e.is_retryable(), "a lost connection must be retryable, got {:?}: {e}", e.kind);
                failures += 1;
                assert!(failures <= 4, "write did not recover: {e}");
            }
        }
    }
    w.sync().await.unwrap();
    w.finish().await.unwrap();
    assert!(ls_vfs::read_all(&backend, &q).await.unwrap() == big[..]);

    // After close() the backend reconnects on demand.
    backend.close().await;
    assert_eq!(backend.open_connections(), 0);
    assert_eq!(backend.stat(&q).await.unwrap().size, 3 << 20);
}

#[tokio::test]
async fn unreachable_server_is_a_transient_error() {
    // Bind and release a port so nothing listens on it.
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let dir = tempfile::tempdir().unwrap();
    let e = SftpBackend::connect(config(port, password(), dir.path().join("kh"))).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::Transient, "{e}");
}

// -------------------------------------------------------------- ProxyJump

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn proxy_jump_through_a_second_server() {
    let jump = TestServer::start(ServerOptions::default()).await;
    let target = TestServer::start(ServerOptions::default()).await;
    let dir = tempfile::tempdir().unwrap();
    let kh = dir.path().join("known_hosts");
    // Both hosts are verified, each against its own key.
    std::fs::write(
        &kh,
        known_hosts_line(jump.port, &jump.public_key()) + &known_hosts_line(target.port, &target.public_key()),
    )
    .unwrap();
    let mut cfg = config(target.port, password(), kh.clone());
    cfg.proxy_jump = Some(Box::new(config(jump.port, password(), kh.clone())));
    cfg.max_connections = 2;
    let backend = SftpBackend::connect(cfg).await.unwrap();

    let data = payload(1 << 20, 11);
    let p = vp("via-jump.bin");
    ls_vfs::write_all(&backend, &p, data.clone(), WriteOptions { overwrite: true, ..Default::default() })
        .await
        .unwrap();
    assert!(ls_vfs::read_all(&backend, &p).await.unwrap() == data[..]);
    assert!(target.root().join("via-jump.bin").is_file());
    assert_eq!(std::fs::read_dir(jump.root()).unwrap().count(), 0, "nothing may land on the jump host");
    assert!(jump.stats.tunnels.load(Ordering::Relaxed) >= 1);
    assert_eq!(jump.stats.sessions.load(Ordering::Relaxed), 0, "the jump host only forwards");

    // The jump host's key is checked as well.
    let bad = dir.path().join("kh2");
    std::fs::write(
        &bad,
        known_hosts_line(jump.port, support::new_key().public_key())
            + &known_hosts_line(target.port, &target.public_key()),
    )
    .unwrap();
    let mut cfg = config(target.port, password(), bad.clone());
    cfg.proxy_jump = Some(Box::new(config(jump.port, password(), bad)));
    let e = SftpBackend::connect(cfg).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::Untrusted, "{e}");
}

// ------------------------------------------------------------ writer rules

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn temp_names_direct_writes_and_resume() {
    let (server, backend, _dir) = pair(ServerOptions::default()).await;
    let names = || {
        let mut v: Vec<String> = std::fs::read_dir(server.root())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    };
    let data = payload(500_000, 1);

    // SAFE-1: the bytes go to `<name>.<id>.lspart` next to the target.
    let p = vp("report.pdf");
    let w = backend.begin_write(&p, WriteOptions { overwrite: true, ..Default::default() }).await.unwrap();
    w.write_at(0, data.slice(..250_000)).await.unwrap();
    w.sync().await.unwrap();
    let state = w.resume_state().unwrap();
    let temp = state["temp"].as_str().unwrap().to_string();
    assert!(temp.starts_with("report.pdf.") && temp.ends_with(".lspart"), "{temp}");
    assert_eq!(names(), vec![temp.clone()]);
    // abort(true) keeps the partial file for a resume ...
    w.abort(true).await.unwrap();
    assert_eq!(names(), vec![temp.clone()]);
    assert_eq!(std::fs::metadata(server.root().join(&temp)).unwrap().len(), 250_000);

    // ... which reopens the same file without truncating it.
    let w = backend
        .begin_write(&p, WriteOptions { overwrite: true, resume: Some(state.clone()), ..Default::default() })
        .await
        .unwrap();
    assert_eq!(w.resume_state().unwrap(), state);
    assert_eq!(
        std::fs::metadata(server.root().join(&temp)).unwrap().len(),
        250_000,
        "resume truncated the partial file"
    );
    w.write_at(250_000, data.slice(250_000..)).await.unwrap();
    w.finish().await.unwrap();
    assert_eq!(names(), vec!["report.pdf".to_string()]);
    assert!(std::fs::read(server.root().join("report.pdf")).unwrap() == data[..]);

    // A resume whose partial file is gone must fail instead of silently starting an empty file.
    let e = backend
        .begin_write(&p, WriteOptions { overwrite: true, resume: Some(state), ..Default::default() })
        .await
        .err()
        .expect("resume without its partial file must fail");
    assert_eq!(e.kind, ErrorKind::NotFound, "{e}");
    assert_eq!(names(), vec!["report.pdf".to_string()]);

    // State naming some other file is not followed: a fresh partial file is used.
    let evil = serde_json::json!({ "v": 1, "temp": "report.pdf", "direct": false });
    let w = backend
        .begin_write(&p, WriteOptions { overwrite: true, resume: Some(evil), ..Default::default() })
        .await
        .unwrap();
    assert_ne!(w.resume_state().unwrap()["temp"], "report.pdf");
    w.abort(false).await.unwrap();
    assert!(
        std::fs::read(server.root().join("report.pdf")).unwrap() == data[..],
        "a forged resume state damaged the target"
    );
    assert_eq!(names(), vec!["report.pdf".to_string()]);

    // overwrite = false is checked again in finish(): the target appeared meanwhile.
    let q = vp("late.bin");
    let w = backend.begin_write(&q, WriteOptions { overwrite: false, ..Default::default() }).await.unwrap();
    w.write_at(0, data.slice(..1000)).await.unwrap();
    std::fs::write(server.root().join("late.bin"), b"someone else").unwrap();
    let e = w.finish().await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::AlreadyExists, "{e}");
    assert_eq!(std::fs::read(server.root().join("late.bin")).unwrap(), b"someone else");
    assert_eq!(names(), vec!["late.bin".to_string(), "report.pdf".to_string()], "the partial file must be cleaned up");

    // Direct writes use the final name from the start (SAFE-1 opt-out).
    let d = vp("direct.bin");
    let w =
        backend.begin_write(&d, WriteOptions { overwrite: true, direct: true, ..Default::default() }).await.unwrap();
    assert!(names().contains(&"direct.bin".to_string()));
    assert!(!names().iter().any(|n| n.ends_with(".lspart")));
    w.write_at(0, data.clone()).await.unwrap();
    assert_eq!(w.finish().await.unwrap().size, 500_000);
    let e = backend
        .begin_write(&d, WriteOptions { overwrite: false, direct: true, ..Default::default() })
        .await
        .err()
        .unwrap();
    assert_eq!(e.kind, ErrorKind::AlreadyExists);
    assert!(std::fs::read(server.root().join("direct.bin")).unwrap() == data[..]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn listing_streams_in_batches_and_deletes_are_batched() {
    let (server, backend, _dir) = pair(ServerOptions::default()).await;
    std::fs::create_dir_all(server.root().join("many/deep/er")).unwrap();
    for i in 0..1203 {
        std::fs::write(server.root().join(format!("many/f{i:04}")), b"x").unwrap();
    }
    std::fs::write(server.root().join("many/deep/er/leaf"), b"leaf").unwrap();

    let mut batches = Vec::new();
    let mut stream = backend.list(&vp("many"), false);
    while let Some(b) = stream.next().await {
        batches.push(b.unwrap());
    }
    assert!(batches.len() >= 3, "{} batches", batches.len());
    assert!(batches.iter().all(|b| !b.is_empty() && b.len() <= 500));
    let all: Vec<_> = batches.into_iter().flatten().collect();
    assert_eq!(all.len(), 1204);
    assert!(all.iter().all(|e| e.name() != "." && e.name() != ".."));
    assert_eq!(all.iter().filter(|e| e.is_dir()).count(), 1);

    let rec = ls_vfs::list_all(&backend, &vp("many"), true).await.unwrap();
    assert_eq!(rec.len(), 1204 + 2);
    let leaf = rec.iter().find(|e| e.name() == "leaf").unwrap();
    assert_eq!((leaf.path.as_str(), leaf.size, leaf.is_file()), ("many/deep/er/leaf", 4, true));

    let e = backend.list(&vp("many/nope"), true).next().await.unwrap().unwrap_err();
    assert_eq!(e.kind, ErrorKind::NotFound, "{e}");

    // 1203 files plus two that do not exist: one result each, in order.
    let mut items: Vec<DeleteItem> =
        all.iter().filter(|e| e.is_file()).map(|e| DeleteItem::file(e.path.clone())).collect();
    items.insert(0, DeleteItem::file(vp("many/ghost")));
    items.push(DeleteItem::dir(vp("many")));
    let results = backend.delete(&items).await;
    assert_eq!(results.len(), items.len());
    assert_eq!(results[0].as_ref().unwrap_err().kind, ErrorKind::NotFound);
    assert!(results[1..results.len() - 1].iter().all(|r| r.is_ok()));
    assert!(results[results.len() - 1].is_err(), "a folder that is not empty must not be deleted");
    assert_eq!(std::fs::read_dir(server.root().join("many")).unwrap().count(), 1);

    // mkdir creates missing parents and accepts existing folders, but not files.
    backend.mkdir(&vp("a/b/c/d")).await.unwrap();
    backend.mkdir(&vp("a/b")).await.unwrap();
    assert!(server.root().join("a/b/c/d").is_dir());
    std::fs::write(server.root().join("a/file"), b"").unwrap();
    assert!(backend.mkdir(&vp("a/file")).await.is_err());
}

#[cfg(unix)]
#[tokio::test]
async fn symlinks_are_reported_not_followed() {
    let (server, backend, _dir) = pair(ServerOptions::default()).await;
    std::fs::create_dir_all(server.root().join("real/inner")).unwrap();
    std::fs::write(server.root().join("real/inner/f"), b"data").unwrap();
    std::os::unix::fs::symlink("real", server.root().join("link")).unwrap();
    // A cycle: following links would never finish.
    std::os::unix::fs::symlink("..", server.root().join("real/inner/up")).unwrap();

    let all = ls_vfs::list_all(&backend, &VPath::root(), true).await.unwrap();
    let link = all.iter().find(|e| e.path.as_str() == "link").unwrap();
    assert_eq!(link.kind, ls_vfs::EntryKind::Symlink);
    assert_eq!(link.link_target.as_deref(), Some("real"));
    assert!(!all.iter().any(|e| e.path.as_str().starts_with("link/")), "listing followed a link");
    let up = all.iter().find(|e| e.name() == "up").unwrap();
    assert_eq!((up.kind, up.link_target.as_deref()), (ls_vfs::EntryKind::Symlink, Some("..")));
    let st = backend.stat(&vp("link")).await.unwrap();
    assert_eq!((st.kind, st.link_target.as_deref()), (ls_vfs::EntryKind::Symlink, Some("real")));
}
