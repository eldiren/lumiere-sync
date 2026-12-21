//! SFTP downloads through the engine from the in-process test server of
//! `ls-backend-sftp`, optionally behind its delaying TCP forwarder to stand
//! in for a long-distance link (spec §12.1 rows 3 and 4).

use crate::sftp_support::{self as support, LatencyProxy, ServerOptions, TestServer};
use crate::util::*;
use ls_backend_sftp::{SftpAuth, SftpBackend, SftpConfig};
use ls_engine::{ConflictPolicy, Dest, EngineSettings, JobSpec, Location, MapResolver};
use ls_vfs::{Backend, VPath};
use serde_json::json;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

const HOST: &str = "127.0.0.1";
const REMOTE: &str = "sftp";

/// The server, the optional delaying forwarder in front of it, and the port
/// and known_hosts file a client should use.
struct Rig {
    server: TestServer,
    _proxy: Option<LatencyProxy>,
    port: u16,
    known_hosts: std::path::PathBuf,
}

impl Rig {
    async fn start(scratch: &Path, rtt_ms: u64) -> Res<Self> {
        let server = TestServer::start(ServerOptions::default()).await;
        let proxy = match rtt_ms {
            0 => None,
            ms => Some(LatencyProxy::start(server.port, Duration::from_micros(ms * 500)).await),
        };
        let port = proxy.as_ref().map_or(server.port, |p| p.port);
        let known_hosts = scratch.join("sftp-known-hosts");
        let key = server.public_key().to_openssh().map_err(|e| e.to_string())?;
        std::fs::write(&known_hosts, format!("[{HOST}]:{port} {key}\n"))?;
        Ok(Self { server, _proxy: proxy, port, known_hosts })
    }

    /// Print how long one request and its reply really take through the forwarder.
    async fn calibrate(&self, scenario: &str, rtt_ms: u64, path: &str) -> Res<()> {
        let b = self.connect(1).await?;
        let p = VPath::parse(path)?;
        let mut ms = vec![];
        for _ in 0..9 {
            let started = Instant::now();
            b.stat(&p).await?;
            ms.push(started.elapsed().as_secs_f64() * 1000.0);
        }
        b.close().await;
        emit(json!({
            "scenario": scenario,
            "step": "calibration",
            "requested_rtt_ms": rtt_ms,
            "measured_request_reply_ms": summary(&ms),
        }));
        Ok(())
    }

    async fn connect(&self, max_connections: usize) -> Res<SftpBackend> {
        let mut cfg = SftpConfig::new(HOST, support::USER, SftpAuth::Password(support::PASSWORD.into()));
        cfg.port = self.port;
        cfg.known_hosts = Some(self.known_hosts.clone());
        cfg.root = "/".into();
        cfg.max_connections = max_connections;
        Ok(SftpBackend::connect(cfg).await?)
    }
}

/// How many SSH connections and parallel files a run may use.
#[derive(Clone, Copy)]
pub struct Variant {
    pub name: &'static str,
    /// `None` = the shipped defaults (4 pooled connections, 8 small files at a time).
    pub limit: Option<usize>,
}

impl Variant {
    pub fn parse(s: &str) -> Res<Self> {
        Ok(match s {
            "default" => Self { name: "default", limit: None },
            "single" => Self { name: "single", limit: Some(1) },
            "two" => Self { name: "two", limit: Some(2) },
            _ => return Err(format!("unknown variant {s:?}: use default, single or two").into()),
        })
    }
    fn settings(self) -> EngineSettings {
        let mut s = EngineSettings::default();
        if let Some(n) = self.limit {
            // What a remote saved with `max_connections = n` gets, plus no more files at a time than that.
            s.endpoint_connections.insert(REMOTE.into(), n);
            s.parallel_small_files = n;
            s.parallel_large_files = n.min(s.parallel_large_files);
        }
        s
    }
}

pub struct SftpArgs {
    pub rtt_ms: u64,
    pub runs: usize,
    pub variants: Vec<Variant>,
}

async fn timed_copy(
    scratch: &Path,
    rig: &Rig,
    variant: Variant,
    source: &str,
) -> Res<(JobRun, f64, std::path::PathBuf, usize)> {
    let dest = fresh_dir(scratch, "sftp-dest")?;
    let sessions_before = rig.server.stats.sessions.load(Ordering::Relaxed);
    let started = Instant::now();
    let backend = rig.connect(variant.limit.unwrap_or(4)).await?;
    let connect_seconds = started.elapsed().as_secs_f64();
    let backend: Arc<SftpBackend> = Arc::new(backend);
    let resolver = MapResolver::new().with(REMOTE, backend.clone());
    let engine = open_engine(&scratch.join("sftp-journal"), Arc::new(resolver), variant.settings())?;
    let into = Location::parse(dest.to_str().ok_or("scratch path is not UTF-8")?)?;
    let spec = JobSpec::copy(vec![Location::new(REMOTE, VPath::parse(source)?)], Dest::Into(into)).with(|o| {
        o.conflict = ConflictPolicy::Overwrite;
        o.non_interactive = true;
        if let Some(n) = variant.limit {
            o.max_connections = Some(n);
        }
    });
    let mut run = run_job(&engine, spec).await?;
    // The first connection is opened before the job exists; count it in.
    run.seconds += connect_seconds;
    engine.shutdown().await;
    backend.close().await;
    let sessions = rig.server.stats.sessions.load(Ordering::Relaxed) - sessions_before;
    Ok((run, connect_seconds, dest, sessions))
}

pub async fn large(scratch: &Path, size: u64, args: SftpArgs) -> Res<()> {
    require_space(scratch, size * 2)?;
    let rig = Rig::start(scratch, args.rtt_ms).await?;
    let data = PatternData::new(size, 0x5EED_0002);
    let (d, file) = (data.clone(), rig.server.root().join("big.bin"));
    let expected = tokio::task::spawn_blocking(move || d.write_file(&file).map(|()| d.blake3())).await??;
    rig.calibrate("sftp-large", args.rtt_ms, "big.bin").await?;
    let mut medians = vec![];
    for variant in &args.variants {
        let (mut secs, mut rates) = (vec![], vec![]);
        for i in 0..args.runs {
            let (run, connect_seconds, dest, sessions) = timed_copy(scratch, &rig, *variant, "big.bin").await?;
            let file = dest.join("big.bin");
            let (hash, _) = tokio::task::spawn_blocking(move || hash_file(&file)).await??;
            if hash != expected {
                return Err(format!("downloaded file is wrong: BLAKE3 {hash}, expected {expected}").into());
            }
            std::fs::remove_dir_all(&dest)?;
            let outcome = run.outcome();
            let rate = size as f64 / MIB as f64 / run.seconds;
            secs.push(run.seconds);
            rates.push(rate);
            emit(json!({
                "scenario": "sftp-large",
                "variant": variant.name,
                "run": i + 1,
                "size_mib": size / MIB,
                "emulated_rtt_ms": args.rtt_ms,
                "seconds": round(run.seconds, 3),
                "of_which_first_connect_seconds": round(connect_seconds, 3),
                "mib_per_s": round(rate, 2),
                "ssh_connections_opened": sessions,
                "engine_verified": outcome.as_ref().and_then(|o| o.verified).map(|v| v.label()),
                "strategy": outcome.as_ref().and_then(|o| o.strategy).map(|s| format!("{s:?}")),
                "blake3_matches": true,
                "segments_peak_engine": outcome.as_ref().map(|o| o.connections_peak),
                "segments_settled": run.conn_settled,
                "segments_timeline": run.timeline_json(),
                "process_cpu_seconds": round(run.cpu_seconds, 2),
                "process_peak_working_set_mib": mib(self_stats().peak_working_set),
            }));
        }
        medians.push((variant.name, median(&rates)));
        emit(json!({
            "scenario": "sftp-large",
            "variant": variant.name,
            "emulated_rtt_ms": args.rtt_ms,
            "summary": { "seconds": summary(&secs), "mib_per_s": summary(&rates) },
        }));
    }
    speed_ups("sftp-large", &medians);
    Ok(())
}

fn speed_ups(scenario: &str, medians: &[(&'static str, f64)]) {
    let Some((_, single)) = medians.iter().find(|(n, _)| *n == "single") else { return };
    for (name, rate) in medians.iter().filter(|(n, _)| *n != "single") {
        emit(json!({
            "scenario": scenario,
            "speed_up_over_single": { "variant": name, "ratio_of_medians": round(rate / single, 2) },
        }));
    }
}

pub async fn small(scratch: &Path, files: usize, file_bytes: usize, dirs: usize, args: SftpArgs) -> Res<()> {
    require_space(scratch, (files * file_bytes) as u64 * 2)?;
    let rig = Rig::start(scratch, args.rtt_ms).await?;
    let data = PatternData::new(u64::MAX, 0x5EED_0003);
    let root = rig.server.root().join("small");
    let dirs = dirs.clamp(1, files.max(1));
    for d in 0..dirs {
        std::fs::create_dir_all(root.join(format!("d{d:03}")))?;
    }
    for i in 0..files {
        let mut body = Vec::with_capacity(file_bytes);
        let mut off = i as u64 * 7919;
        while body.len() < file_bytes {
            let c = data.chunk(off, file_bytes - body.len());
            off += c.len() as u64;
            body.extend_from_slice(&c);
        }
        std::fs::write(root.join(format!("d{:03}/file-{i:06}.bin", i % dirs)), body)?;
    }
    rig.calibrate("sftp-small", args.rtt_ms, "small").await?;
    let mut medians = vec![];
    for variant in &args.variants {
        let (mut secs, mut rates) = (vec![], vec![]);
        for i in 0..args.runs {
            let (run, connect_seconds, dest, sessions) = timed_copy(scratch, &rig, *variant, "small").await?;
            // Every file must have arrived with the same bytes.
            let (src, got) = (root.clone(), dest.join("small"));
            let checked = tokio::task::spawn_blocking(move || -> Res<usize> {
                let mut n = 0;
                for d in std::fs::read_dir(&src)? {
                    let d = d?;
                    for f in std::fs::read_dir(d.path())? {
                        let f = f?;
                        let copy = got.join(d.file_name()).join(f.file_name());
                        if std::fs::read(f.path())? != std::fs::read(&copy)? {
                            return Err(format!("{} differs from its source", copy.display()).into());
                        }
                        n += 1;
                    }
                }
                Ok(n)
            })
            .await??;
            if checked != files || run.view.done_items < files as u64 {
                return Err(format!("{checked} of {files} files arrived").into());
            }
            std::fs::remove_dir_all(&dest)?;
            let rate = files as f64 / run.seconds;
            secs.push(run.seconds);
            rates.push(rate);
            emit(json!({
                "scenario": "sftp-small",
                "variant": variant.name,
                "run": i + 1,
                "files": files,
                "file_bytes": file_bytes,
                "folders": dirs,
                "emulated_rtt_ms": args.rtt_ms,
                "seconds": round(run.seconds, 3),
                "of_which_first_connect_seconds": round(connect_seconds, 3),
                "files_per_s": round(rate, 2),
                "ssh_connections_opened": sessions,
                "all_files_identical": true,
                "process_cpu_seconds": round(run.cpu_seconds, 2),
                "process_peak_working_set_mib": mib(self_stats().peak_working_set),
            }));
        }
        medians.push((variant.name, median(&rates)));
        emit(json!({
            "scenario": "sftp-small",
            "variant": variant.name,
            "files": files,
            "emulated_rtt_ms": args.rtt_ms,
            "summary": { "seconds": summary(&secs), "files_per_s": summary(&rates) },
        }));
    }
    speed_ups("sftp-small", &medians);
    Ok(())
}
