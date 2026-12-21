//! `lsync-bench`: measures the performance targets of spec §12.1 on one
//! machine. Servers run inside this process on 127.0.0.1; nothing leaves the
//! machine. Every run prints one JSON line, every scenario a summary line with
//! the median, smallest and largest value. See `docs/PERFORMANCE.md`.

mod compare;
mod http;
mod memory;
mod rename;
mod sftp;
mod small;
mod util;

#[path = "../../ls-backend-sftp/tests/support/mod.rs"]
mod sftp_support;

#[path = "../../ls-backend-s3/tests/common/mod.rs"]
mod s3_support;

use clap::{Parser, Subcommand};
use ls_engine::VerifyMode;
use std::path::PathBuf;
use util::{MIB, Res};

#[derive(Parser)]
#[command(name = "lsync-bench", about = "Measure the performance targets of spec §12.1")]
struct Cli {
    /// Folder for test data. Large files are written here and removed afterwards.
    #[arg(long, global = true, env = "LSYNC_BENCH_SCRATCH")]
    scratch: Option<PathBuf>,
    /// Runs per variant; the summary reports their median
    #[arg(long, global = true, default_value_t = 5)]
    runs: usize,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// HTTP download from a server that limits every connection (row 1)
    HttpThrottled {
        #[arg(long, default_value_t = 10240)]
        size_mib: u64,
        /// Limit per connection, MiB per second
        #[arg(long, default_value_t = 10.0)]
        per_conn_mib_s: f64,
        /// Comma-separated: single, default, initial16
        #[arg(long, default_value = "single,default,initial16")]
        variants: String,
    },
    /// HTTP download from an unthrottled server on loopback (row 2)
    HttpLoopback {
        #[arg(long, default_value_t = 10240)]
        size_mib: u64,
        /// Comma-separated: single, default, initial16
        #[arg(long, default_value = "default,single")]
        variants: String,
        /// auto (the default: size, plus a checksum where the server has one) or readback
        #[arg(long, default_value = "auto")]
        verify: String,
        /// Also measure the server and client without the disk, and the disk alone
        #[arg(long)]
        diagnose: bool,
    },
    /// One large SFTP download (row 3)
    SftpLarge {
        #[arg(long, default_value_t = 10240)]
        size_mib: u64,
        /// Emulated round-trip time; 0 = plain loopback
        #[arg(long, default_value_t = 100)]
        rtt_ms: u64,
        /// Comma-separated: single, default, two
        #[arg(long, default_value = "single,default")]
        variants: String,
    },
    /// Many small files over SFTP (row 4)
    SftpSmall {
        #[arg(long, default_value_t = 10000)]
        files: usize,
        #[arg(long, default_value_t = 10)]
        file_kb: usize,
        /// Folders the files are spread over
        #[arg(long, default_value_t = 10)]
        dirs: usize,
        #[arg(long, default_value_t = 50)]
        rtt_ms: u64,
        /// Comma-separated: default, single, two
        #[arg(long, default_value = "default,two,single")]
        variants: String,
    },
    /// Rename a folder of objects on storage without folder rename (row 5)
    Rename {
        #[arg(long, default_value_t = 1000)]
        objects: usize,
        /// storj-like, object-store or s3
        #[arg(long, default_value = "storj-like")]
        backend: String,
        /// Delay added to every request of the in-memory backends, to stand in for a round trip
        #[arg(long, default_value_t = 0)]
        latency_ms: u64,
    },
    /// Where the time for a small file goes: flush, journal or engine (finding under row 4)
    SmallLocal {
        #[arg(long, default_value_t = 2000)]
        files: usize,
        #[arg(long, default_value_t = 10)]
        file_kb: usize,
    },
    /// Compare and plan two local folder trees (row 6)
    Compare {
        /// Files per side
        #[arg(long, default_value_t = 1_000_000)]
        files: usize,
        #[arg(long, default_value_t = 1000)]
        dirs: usize,
        #[arg(long, default_value_t = 0)]
        file_bytes: usize,
        /// Keep the trees afterwards, and reuse them if they are there
        #[arg(long)]
        keep: bool,
        /// Only delete trees kept by an earlier run
        #[arg(long)]
        delete_only: bool,
    },
    /// Memory of `lsync` under load and of the desktop app when idle (row 8)
    Memory {
        #[command(subcommand)]
        cmd: MemoryCmd,
    },
}

#[derive(Subcommand)]
enum MemoryCmd {
    /// Peak memory of `lsync get` downloading from a loopback server
    LsyncGet {
        /// Path of the lsync program
        #[arg(long)]
        lsync: PathBuf,
        #[arg(long, default_value_t = 10240)]
        size_mib: u64,
        /// Connections per file (default: lsync's own default)
        #[arg(long)]
        connections: Option<usize>,
    },
    /// Peak memory of `lsync cp` uploading local files to the in-process S3 server
    LsyncUpload {
        /// Path of the lsync program
        #[arg(long)]
        lsync: PathBuf,
        /// Size of each file
        #[arg(long, default_value_t = 10240)]
        size_mib: u64,
        /// Files uploaded in one command; the server keeps them in memory
        #[arg(long, default_value_t = 2)]
        files: usize,
    },
    /// Peak memory of the desktop app while it runs a download and an upload queued through lsync
    AppLoad {
        /// Path of the lumiere-sync program
        #[arg(long)]
        app: PathBuf,
        /// Path of the lsync program
        #[arg(long)]
        lsync: PathBuf,
        /// Size of the download and of each uploaded file
        #[arg(long, default_value_t = 10240)]
        size_mib: u64,
        #[arg(long, default_value_t = 2)]
        files: usize,
    },
    /// Memory of the desktop app after sitting idle
    AppIdle {
        /// Path of the lumiere-sync program
        #[arg(long)]
        app: PathBuf,
        /// LSYNC_HOME for the app; never the real one
        #[arg(long)]
        home: PathBuf,
        #[arg(long, default_value_t = 20)]
        wait_secs: u64,
    },
    /// Frame times of the desktop app with a long queue and running downloads (row 7).
    /// Needs an app built with --features frame-log; its window must stay visible.
    AppFrames {
        #[arg(long)]
        app: PathBuf,
        #[arg(long)]
        lsync: PathBuf,
        #[arg(long, default_value_t = 1000)]
        jobs: usize,
        /// Downloads running meanwhile
        #[arg(long, default_value_t = 4)]
        downloads: usize,
    },
    /// Fill the journal under a scratch LSYNC_HOME with paused jobs
    SeedQueue {
        #[arg(long)]
        home: PathBuf,
        #[arg(long, default_value_t = 1000)]
        jobs: usize,
    },
}

fn list<T>(s: &str, parse: impl Fn(&str) -> Res<T>) -> Res<Vec<T>> {
    s.split(',').map(str::trim).filter(|v| !v.is_empty()).map(parse).collect()
}

/// Windows timers tick every 15.6 ms unless a program asks for more. The
/// delays this tool injects (per-connection pacing, emulated round trips)
/// need millisecond accuracy.
fn precise_timers() {
    #[cfg(windows)]
    // SAFETY: plain call without pointers; the setting ends with the process.
    unsafe {
        windows_sys::Win32::Media::timeBeginPeriod(1);
    }
}

async fn run(cli: Cli) -> Res<()> {
    let scratch = cli.scratch.unwrap_or_else(|| std::env::temp_dir().join("lsync-bench"));
    std::fs::create_dir_all(&scratch)?;
    let scratch = scratch.canonicalize()?;
    #[cfg(windows)]
    let scratch = PathBuf::from(scratch.to_string_lossy().trim_start_matches(r"\\?\").to_string());
    // The SFTP test server keeps its files in a temporary folder: put that in the scratch folder too.
    let _ = tempfile::env::override_temp_dir(&scratch);
    let runs = cli.runs.max(1);
    match cli.cmd {
        Cmd::HttpThrottled { size_mib, per_conn_mib_s, variants } => {
            let args = http::HttpArgs {
                scenario: "http-throttled",
                size: size_mib * MIB,
                per_conn_bps: (per_conn_mib_s * MIB as f64) as u64,
                runs,
                variants: list(&variants, http::Variant::parse)?,
                verify: VerifyMode::Auto,
                diagnose: false,
            };
            http::run(&scratch, args).await
        }
        Cmd::HttpLoopback { size_mib, variants, verify, diagnose } => {
            let verify = match verify.as_str() {
                "auto" => VerifyMode::Auto,
                "readback" => VerifyMode::ReadBack,
                other => return Err(format!("unknown verify mode {other:?}: use auto or readback").into()),
            };
            let args = http::HttpArgs {
                scenario: "http-loopback",
                size: size_mib * MIB,
                per_conn_bps: 0,
                runs,
                variants: list(&variants, http::Variant::parse)?,
                verify,
                diagnose,
            };
            http::run(&scratch, args).await
        }
        Cmd::SftpLarge { size_mib, rtt_ms, variants } => {
            let args = sftp::SftpArgs { rtt_ms, runs, variants: list(&variants, sftp::Variant::parse)? };
            sftp::large(&scratch, size_mib * MIB, args).await
        }
        Cmd::SftpSmall { files, file_kb, dirs, rtt_ms, variants } => {
            let args = sftp::SftpArgs { rtt_ms, runs, variants: list(&variants, sftp::Variant::parse)? };
            sftp::small(&scratch, files, file_kb * 1000, dirs, args).await
        }
        Cmd::Rename { objects, backend, latency_ms } => {
            rename::run(&scratch, rename::Kind::parse(&backend)?, objects, latency_ms, runs).await
        }
        Cmd::SmallLocal { files, file_kb } => small::run(&scratch, files, file_kb * 1000, runs).await,
        Cmd::Compare { files, dirs, file_bytes, keep, delete_only } => {
            compare::run(&scratch, compare::CompareArgs { files, dirs, file_bytes, runs, keep, delete_only }).await
        }
        Cmd::Memory { cmd } => match cmd {
            MemoryCmd::LsyncGet { lsync, size_mib, connections } => {
                memory::lsync_get(&scratch, &lsync, size_mib * MIB, runs, connections).await
            }
            MemoryCmd::LsyncUpload { lsync, size_mib, files } => {
                memory::lsync_upload(&scratch, &lsync, size_mib * MIB, files, runs).await
            }
            MemoryCmd::AppLoad { app, lsync, size_mib, files } => {
                memory::app_load(&scratch, &app, &lsync, size_mib * MIB, files, runs).await
            }
            MemoryCmd::AppFrames { app, lsync, jobs, downloads } => {
                memory::app_frames(&scratch, &app, &lsync, jobs, downloads, runs).await
            }
            MemoryCmd::AppIdle { app, home, wait_secs } => {
                tokio::task::spawn_blocking(move || memory::app_idle(&app, &home, wait_secs, runs)).await?
            }
            MemoryCmd::SeedQueue { home, jobs } => memory::seed_queue(&home, jobs),
        },
    }
}

fn main() {
    precise_timers();
    let cli = Cli::parse();
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("cannot start the runtime");
    let result = rt.block_on(run(cli));
    // Servers and pooled connections may still hold tasks; do not wait for them.
    rt.shutdown_timeout(std::time::Duration::from_secs(2));
    if let Err(e) = result {
        eprintln!("lsync-bench: {e}");
        std::process::exit(1);
    }
}
