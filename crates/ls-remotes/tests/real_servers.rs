//! The backends against real servers: OpenSSH, vsftpd, ProFTPD, Pure-FTPd and MinIO.
//!
//! Start the servers first, then run the tests (docs/TESTING.md):
//! `cargo test -p ls-remotes --test real_servers -- --ignored`

use std::path::PathBuf;
use std::sync::Once;
use std::time::{SystemTime, UNIX_EPOCH};

use ls_backend_ftp::{FtpBackend, FtpConfig, FtpSecurity};
use ls_backend_s3::{S3Backend, S3Config, S3Provider};
use ls_backend_sftp::{HostKeyPolicy, SftpAuth, SftpBackend, SftpConfig};
use ls_testkit::{conformance, payload};
use ls_vfs::{Backend, DeleteItem, ErrorKind, VPath, WriteOptions, list_all, read_all, write_all};

const HOST: &str = "127.0.0.1";
const USER: &str = "tester";
const PASSWORD: &str = "s3cret-pass";

fn keys() -> PathBuf {
    PathBuf::from(std::env::var_os("LSYNC_TEST_DIR").expect("set LSYNC_TEST_DIR (docs/TESTING.md)")).join("keys")
}

/// A name no other test or earlier run uses.
fn unique(label: &str) -> String {
    let t = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    format!("{label}-{t:x}")
}

/// The suite, then names and sizes that servers are known to get wrong, in a folder of its own.
async fn check(b: &dyn Backend, base: &VPath) {
    b.mkdir(base).await.unwrap();
    conformance::run_all(b, base).await.unwrap();

    let names =
        ["with space", " leading", "100% #1 & a+b;c='d'", "[x]{y}(z)", "日本語 ñ 🎉", "-dash", "~tilde", "$HOME `x`"];
    let data = payload(2_000, 9);
    let odd = base.join("odd [names] %20").unwrap();
    b.mkdir(&odd).await.unwrap();
    for n in names {
        let p = odd.join(n).unwrap();
        write_all(b, &p, data.clone(), WriteOptions::default()).await.unwrap_or_else(|e| panic!("write {n:?}: {e}"));
        assert_eq!(read_all(b, &p).await.unwrap(), data, "{n:?}");
        assert_eq!(b.stat(&p).await.unwrap().size, 2_000, "{n:?}");
    }
    let mut listed: Vec<String> =
        list_all(b, &odd, false).await.unwrap().iter().map(|e| e.name().to_string()).collect();
    listed.sort();
    let mut expected = names.map(String::from).to_vec();
    expected.sort();
    assert_eq!(listed, expected);

    // More bytes than any window, and enough files for several listing pages or batches.
    let large = payload(24 * 1024 * 1024 + 7, 10);
    let p = odd.join("large.bin").unwrap();
    conformance::write_exercising_layout(b, &p, &large, WriteOptions::default()).await.unwrap();
    assert!(read_all(b, &p).await.unwrap() == large, "large file differs");

    let mut items: Vec<DeleteItem> =
        list_all(b, &odd, false).await.unwrap().into_iter().map(|e| DeleteItem::file(e.path)).collect();
    items.push(DeleteItem::dir(odd));
    items.push(DeleteItem::dir(base.clone()));
    for r in b.delete(&items).await {
        r.unwrap();
    }
}

// ---------------------------------------------------------------- OpenSSH

fn sftp(auth: SftpAuth) -> SftpConfig {
    let mut c = SftpConfig::new(HOST, USER, auth);
    c.port = 2222;
    c.known_hosts = Some(keys().join("known_hosts"));
    c.root = "/data".into();
    c
}

async fn sftp_suite(auth: SftpAuth, label: &str) {
    let b = SftpBackend::connect(sftp(auth)).await.unwrap();
    check(&b, &b.start_folder().join(&unique(label)).unwrap()).await;
    b.close().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the test servers"]
async fn openssh_password() {
    sftp_suite(SftpAuth::Password(PASSWORD.into()), "password").await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the test servers"]
async fn openssh_ed25519_key() {
    sftp_suite(SftpAuth::KeyFile { path: keys().join("user_ed25519"), passphrase: None }, "ed25519").await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the test servers"]
async fn openssh_rsa_key_with_passphrase() {
    let path = keys().join("user_rsa_encrypted");
    sftp_suite(SftpAuth::KeyFile { path, passphrase: Some("key-pass".into()) }, "rsa").await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the test servers"]
async fn openssh_keyboard_interactive() {
    let answer = std::sync::Arc::new(|_: &str, _: bool| Some(PASSWORD.to_string()));
    sftp_suite(SftpAuth::KeyboardInteractive(answer), "kbd").await;
}

/// The start folder, and every folder above it up to the top of the server, can be listed.
async fn above_the_start(b: &dyn Backend, label: &str) {
    let start = b.start_folder();
    println!("{label}: starts in /{start}");
    check(b, &start.join(&unique(label)).unwrap()).await;
    let mut above = start;
    while let Some(parent) = above.parent() {
        let names = list_all(b, &parent, false).await.unwrap();
        assert!(names.iter().any(|e| e.path == above), "{above} is in /{parent}");
        above = parent;
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the test servers"]
async fn openssh_above_the_start_folder() {
    let mut c = sftp(SftpAuth::Password(PASSWORD.into()));
    for root in ["/data", ""] {
        c.root = root.into();
        let b = SftpBackend::connect(c.clone()).await.unwrap();
        if root.is_empty() {
            assert!(!b.start_folder().is_root(), "OpenSSH starts in the home folder");
            list_all(&b, &VPath::root(), false).await.unwrap();
        } else {
            above_the_start(&b, "above-sftp").await;
        }
        b.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the test servers"]
async fn ftp_above_the_start_folder() {
    for (port, label) in [(2121, "above-vsftpd"), (2122, "above-proftpd"), (2123, "above-pureftpd")] {
        let c = ftp_config(port, FtpSecurity::ExplicitTls);
        let b = FtpBackend::connect(c).await.unwrap();
        above_the_start(&b, label).await;
        b.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the test servers"]
async fn openssh_refusals() {
    let e = SftpBackend::connect(sftp(SftpAuth::Password("wrong".into()))).await.err().unwrap();
    assert_eq!(e.kind, ErrorKind::Auth, "{e}");
    let dir = tempfile::tempdir().unwrap();
    let mut c = sftp(SftpAuth::Password(PASSWORD.into()));
    c.known_hosts = Some(dir.path().join("known_hosts"));
    c.host_key_policy = HostKeyPolicy::Strict;
    let e = SftpBackend::connect(c).await.err().unwrap();
    assert_eq!(e.kind, ErrorKind::Untrusted, "{e}");
}

// -------------------------------------------------------------------- FTP

fn ftp_config(port: u16, security: FtpSecurity) -> FtpConfig {
    // Trust the throwaway CA in this process only. Certificates are really verified.
    static TRUST: Once = Once::new();
    // SAFETY: done once, before this process makes its first TLS connection.
    TRUST.call_once(|| unsafe { std::env::set_var("SSL_CERT_FILE", keys().join("ca.pem")) });
    FtpConfig { host: HOST.into(), port, user: USER.into(), password: PASSWORD.into(), security, ..Default::default() }
}

async fn ftp(port: u16, security: FtpSecurity) -> FtpBackend {
    let b = FtpBackend::connect(ftp_config(port, security)).await.unwrap();
    assert_eq!(b.is_encrypted(), security != FtpSecurity::Plain);
    b
}

async fn ftp_suite(port: u16, security: FtpSecurity, label: &str) {
    let b = ftp(port, security).await;
    println!("{label}: {:?}", b.capabilities());
    check(&b, &b.start_folder().join(&unique(label)).unwrap()).await;
    b.close().await;
}

macro_rules! ftp_tests {
    ($($name:ident: $port:expr, $security:ident;)+) => {$(
        #[tokio::test(flavor = "multi_thread")]
        #[ignore = "needs the test servers"]
        async fn $name() {
            ftp_suite($port, FtpSecurity::$security, stringify!($name)).await;
        }
    )+};
}

ftp_tests! {
    vsftpd_plain: 2121, Plain;
    vsftpd_explicit_tls: 2121, ExplicitTls;
    vsftpd_implicit_tls: 2990, ImplicitTls;
    proftpd_plain: 2122, Plain;
    proftpd_explicit_tls: 2122, ExplicitTls;
    proftpd_tls13_only: 2124, ExplicitTls;
    pure_ftpd_plain: 2123, Plain;
    pure_ftpd_explicit_tls: 2123, ExplicitTls;
}

// ------------------------------------------------------------------ MinIO

fn minio(bucket: Option<&str>, prefix: &str) -> S3Config {
    S3Config {
        provider: S3Provider::Minio,
        endpoint: Some("http://127.0.0.1:19000".into()),
        region: None,
        access_key: USER.into(),
        secret_key: PASSWORD.into(),
        session_token: None,
        bucket: bucket.map(String::from),
        prefix: prefix.into(),
        path_style: None,
        max_connections: 0,
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the test servers"]
async fn minio_all_buckets_then_one() {
    let all = S3Backend::connect(minio(None, "")).await.unwrap();
    let bucket = unique("conf");
    let root = VPath::parse(&bucket).unwrap();
    all.mkdir(&root).await.unwrap();
    check(&all, &root.join("via list").unwrap()).await;
    let one = S3Backend::connect(minio(Some(&bucket), "team/data")).await.unwrap();
    check(&one, &VPath::parse("base").unwrap()).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the test servers"]
async fn minio_wrong_secret() {
    let mut c = minio(None, "");
    c.secret_key = "wrong-secret".into();
    let e = match S3Backend::connect(c).await {
        Err(e) => e,
        Ok(b) => list_all(&b, &VPath::root(), false).await.unwrap_err(),
    };
    assert_eq!(e.kind, ErrorKind::Auth, "{e}");
}
