//! Checks against a scripted control connection, for behaviour the in-process
//! libunftp server cannot show: `MFMT`, login failures, a server without
//! `MLST`, and a relative backend root.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use ls_backend_ftp::{FtpBackend, FtpConfig, FtpSecurity};
use ls_vfs::{Backend, ErrorKind, MtimeSupport, VPath};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

const PASSWORD: &str = "right-horse-battery";

/// Serve scripted replies on every connection; returns the port and the log
/// of command lines received.
async fn scripted_server(features: &'static [&'static str]) -> (u16, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let log = Arc::new(Mutex::new(Vec::new()));
    let shared = log.clone();
    tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            let log = shared.clone();
            tokio::spawn(async move {
                let (rd, mut wr) = sock.into_split();
                let mut lines = BufReader::new(rd).lines();
                let _ = wr.write_all(b"220 scripted server ready\r\n").await;
                while let Ok(Some(line)) = lines.next_line().await {
                    log.lock().unwrap().push(line.clone());
                    let (cmd, arg) = line.split_once(' ').unwrap_or((line.as_str(), ""));
                    let reply = match cmd.to_ascii_uppercase().as_str() {
                        "USER" => "331 Password required".to_string(),
                        "PASS" if arg == PASSWORD => "230 Logged in".to_string(),
                        "PASS" => "530 Login incorrect.".to_string(),
                        "FEAT" => {
                            let mut s = String::from("211-Features:\r\n");
                            for f in features {
                                s.push_str(&format!(" {f}\r\n"));
                            }
                            s + "211 End"
                        }
                        "OPTS" | "TYPE" | "NOOP" => "200 OK".to_string(),
                        "PWD" => "257 \"/home/tester\" is the current directory".to_string(),
                        "CWD" if arg.ends_with("/a folder") => "250 OK".to_string(),
                        "CWD" => "550 Not a directory".to_string(),
                        "SIZE" if arg.ends_with("missing.bin") => "550 Could not get file size.".to_string(),
                        "SIZE" => "213 4242424242".to_string(),
                        "MDTM" => "213 20200913122640".to_string(),
                        "MFMT" if arg.ends_with("locked.bin") => "550 Permission denied".to_string(),
                        "MFMT" => format!("213 Modify={}", arg.replacen(' ', "; ", 1)),
                        "QUIT" => "221 Bye".to_string(),
                        _ => "502 Command not implemented".to_string(),
                    };
                    if wr.write_all(format!("{reply}\r\n").as_bytes()).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
    (port, log)
}

fn config(port: u16) -> FtpConfig {
    FtpConfig {
        host: "127.0.0.1".into(),
        port,
        user: "tester".into(),
        password: PASSWORD.into(),
        security: FtpSecurity::Plain,
        connect_timeout: Duration::from_secs(5),
        ..Default::default()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn mfmt_sets_the_modification_time() {
    let (port, log) = scripted_server(&["MFMT", "MDTM", "SIZE", "REST STREAM", "UTF8"]).await;
    let b = FtpBackend::connect(config(port)).await.unwrap();
    let caps = b.capabilities();
    assert_eq!(caps.set_mtime, MtimeSupport::Native);
    assert!(caps.range_read);

    // 2020-09-13 12:26:40.999 UTC; MFMT takes whole seconds.
    let p = VPath::parse("home/tester/dir/file name.bin").unwrap();
    b.set_mtime(&p, 1_600_000_000_999).await.unwrap();
    let err = b.set_mtime(&VPath::parse("home/tester/locked.bin").unwrap(), 0).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::PermissionDenied, "{err}");

    // No MLST on this server: stat is CWD (folder?) then SIZE + MDTM.
    let st = b.stat(&p).await.unwrap();
    assert!(st.is_file());
    assert_eq!((st.size, st.mtime_ms), (4_242_424_242, Some(1_600_000_000_000)));
    assert!(b.stat(&VPath::parse("home/tester/a folder").unwrap()).await.unwrap().is_dir());
    assert_eq!(b.stat(&VPath::parse("home/tester/missing.bin").unwrap()).await.unwrap_err().kind, ErrorKind::NotFound);

    assert_eq!(b.start_folder().as_str(), "home/tester");
    let log = log.lock().unwrap().clone();
    // Every path is absolute.
    assert!(log.contains(&"MFMT 20200913122640 /home/tester/dir/file name.bin".to_string()), "{log:?}");
    assert!(log.contains(&"MFMT 19700101000000 /home/tester/locked.bin".to_string()), "{log:?}");
    assert!(log.contains(&"SIZE /home/tester/dir/file name.bin".to_string()), "{log:?}");
    assert!(log.contains(&"OPTS UTF8 ON".to_string()), "{log:?}");
    assert!(log.contains(&"TYPE I".to_string()), "{log:?}");
    // FEAT is read once, on the first connection, after login.
    assert_eq!(log.iter().filter(|l| l.as_str() == "FEAT").count(), 1);
    assert_eq!(&log[..3], ["USER tester", &format!("PASS {PASSWORD}"), "FEAT"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn without_mfmt_setting_the_time_is_unsupported() {
    let (port, log) = scripted_server(&["SIZE", "MDTM"]).await;
    let b = FtpBackend::connect(config(port)).await.unwrap();
    assert_eq!(b.capabilities().set_mtime, MtimeSupport::None);
    assert!(!b.capabilities().range_read);
    let err = b.set_mtime(&VPath::parse("x").unwrap(), 0).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Unsupported);
    assert!(!log.lock().unwrap().iter().any(|l| l.starts_with("MFMT") || l.starts_with("OPTS")));
}

#[tokio::test(flavor = "multi_thread")]
async fn wrong_password_is_an_auth_error_that_does_not_quote_the_password() {
    let (port, _log) = scripted_server(&[]).await;
    let mut cfg = config(port);
    cfg.password = "wrong-secret-value".into();
    let err = FtpBackend::connect(cfg).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Auth, "{err}");
    assert!(!err.is_retryable());
    let shown = format!("{err} {err:?}");
    assert!(!shown.contains("wrong-secret-value"), "{shown}");
    assert!(shown.contains("530"), "{shown}");
}

#[tokio::test(flavor = "multi_thread")]
async fn unreachable_server_is_a_transient_error() {
    // Bind then drop, so the port is very likely closed.
    let port = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().port();
    let err = FtpBackend::connect(config(port)).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Transient, "{err}");
}
