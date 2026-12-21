//! HTTP downloads through the real engine from a server inside this process:
//! one that limits every connection (spec §12.1 row 1) and one that does not
//! (row 2).

use crate::util::*;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Response, StatusCode, header};
use futures::StreamExt;
use ls_backends::{HttpBackend, HttpOptions};
use ls_engine::{ConflictPolicy, EngineSettings, JobSpec, Location, MapResolver, UrlSource, VerifyMode};
use ls_vfs::{Backend, VPath, VersionPin};
use serde_json::json;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

pub struct SrvState {
    data: PatternData,
    /// Bytes per second for each response body; 0 = unlimited.
    per_conn_bps: u64,
    pub requests: AtomicU64,
    active: AtomicUsize,
    pub peak_active: AtomicUsize,
}

pub struct HttpSrv {
    pub url: String,
    pub state: Arc<SrvState>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for HttpSrv {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Active(Arc<SrvState>);
impl Drop for Active {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::Relaxed);
    }
}

fn parse_range(h: &HeaderMap, len: u64) -> Option<(u64, u64)> {
    let v = h.get(header::RANGE)?.to_str().ok()?.strip_prefix("bytes=")?;
    let (a, b) = v.split_once('-')?;
    let s: u64 = a.parse().ok()?;
    let e: u64 = if b.is_empty() { len.saturating_sub(1) } else { b.parse().ok()? };
    (s < len).then_some((s, e.min(len.saturating_sub(1))))
}

/// Bytes `start..end` of the file, paced to the per-connection limit.
///
/// Pacing is by deadline, not by a sleep per chunk: Windows timers are coarse
/// (about 15 ms), and a sleep per 16 KiB chunk would deliver far less than
/// the configured rate. A late wake-up is caught up, at most 100 ms worth.
fn body(state: Arc<SrvState>, start: u64, end: u64) -> Body {
    let bps = state.per_conn_bps;
    let chunk_max = if bps > 0 { ((bps / 20) as usize).clamp(4096, 64 * 1024) } else { 256 * 1024 };
    let now = live_connection(&state);
    let first = (start, tokio::time::Instant::now(), now);
    Body::from_stream(futures::stream::unfold(first, move |(off, mut due, guard)| {
        let state = state.clone();
        async move {
            if off >= end {
                return None;
            }
            let c = state.data.chunk(off, chunk_max.min((end - off).min(1 << 30) as usize));
            if bps > 0 {
                let now = tokio::time::Instant::now();
                let burst = Duration::from_millis(100);
                if due + burst < now {
                    due = now - burst;
                }
                due += Duration::from_secs_f64(c.len() as f64 / bps as f64);
                if due > now {
                    tokio::time::sleep_until(due).await;
                }
            }
            let next = off + c.len() as u64;
            Some((Ok::<_, std::io::Error>(c), (next, due, guard)))
        }
    }))
}

fn live_connection(state: &Arc<SrvState>) -> Active {
    let live = state.active.fetch_add(1, Ordering::Relaxed) + 1;
    state.peak_active.fetch_max(live, Ordering::Relaxed);
    Active(state.clone())
}

async fn serve(State(s): State<Arc<SrvState>>, h: HeaderMap) -> Response<Body> {
    s.requests.fetch_add(1, Ordering::Relaxed);
    let len = s.data.size;
    let rb = Response::builder()
        .header(header::ETAG, "\"bench-1\"")
        .header(header::LAST_MODIFIED, "Wed, 21 Oct 2015 07:28:00 GMT")
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_TYPE, "application/octet-stream");
    match parse_range(&h, len) {
        Some((a, b)) => rb
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::CONTENT_RANGE, format!("bytes {a}-{b}/{len}"))
            .header(header::CONTENT_LENGTH, b - a + 1)
            .body(body(s, a, b + 1))
            .unwrap(),
        None => rb.header(header::CONTENT_LENGTH, len).body(body(s, 0, len)).unwrap(),
    }
}

impl HttpSrv {
    pub async fn start(data: PatternData, per_conn_bps: u64) -> Res<Self> {
        let state = Arc::new(SrvState {
            data,
            per_conn_bps,
            requests: AtomicU64::new(0),
            active: AtomicUsize::new(0),
            peak_active: AtomicUsize::new(0),
        });
        let app = axum::Router::new().route("/bench.bin", axum::routing::get(serve)).with_state(state.clone());
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/bench.bin", l.local_addr()?);
        let task = tokio::spawn(async move {
            let _ = axum::serve(l, app).await;
        });
        Ok(Self { url, state, task })
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Variant {
    /// One connection per file.
    Single,
    /// The shipped defaults: 4 connections at first, the controller may go to 16.
    Default,
    /// 16 connections from the first second.
    Initial16,
}

impl Variant {
    pub fn parse(s: &str) -> Res<Self> {
        Ok(match s {
            "single" => Self::Single,
            "default" => Self::Default,
            "initial16" => Self::Initial16,
            _ => return Err(format!("unknown variant {s:?}: use single, default or initial16").into()),
        })
    }
    pub fn name(self) -> &'static str {
        match self {
            Self::Single => "single",
            Self::Default => "default",
            Self::Initial16 => "initial16",
        }
    }
}

pub struct HttpArgs {
    pub scenario: &'static str,
    pub size: u64,
    pub per_conn_bps: u64,
    pub runs: usize,
    pub variants: Vec<Variant>,
    pub verify: VerifyMode,
    pub diagnose: bool,
}

async fn one_download(
    scratch: &Path,
    srv: &HttpSrv,
    args: &HttpArgs,
    variant: Variant,
    expected: &str,
) -> Res<serde_json::Value> {
    let dest = fresh_dir(scratch, "http-dest")?;
    let mut settings = EngineSettings::default();
    if variant == Variant::Initial16 {
        settings.initial_connections = 16;
    }
    let engine = open_engine(&scratch.join("http-journal"), Arc::new(MapResolver::new()), settings)?;
    let into = Location::parse(dest.to_str().ok_or("scratch path is not UTF-8")?)?;
    let verify = args.verify;
    let spec = JobSpec::download(UrlSource { url: srv.url.clone(), ..Default::default() }, into).with(|o| {
        o.conflict = ConflictPolicy::Overwrite;
        o.non_interactive = true;
        o.verify = verify;
        if variant == Variant::Single {
            o.max_connections = Some(1);
        }
    });
    srv.state.peak_active.store(0, Ordering::Relaxed);
    let run = run_job(&engine, spec).await?;
    engine.shutdown().await;
    let file = dest.join("bench.bin");
    let on_disk = std::fs::metadata(&file)?.len();
    let (hash, hash_seconds) = tokio::task::spawn_blocking(move || hash_file(&file)).await??;
    if on_disk != args.size || hash != expected {
        return Err(format!("downloaded file is wrong: {on_disk} bytes, BLAKE3 {hash}, expected {expected}").into());
    }
    std::fs::remove_dir_all(&dest)?;
    let outcome = run.outcome();
    let stats = self_stats();
    Ok(json!({
        "scenario": args.scenario,
        "variant": variant.name(),
        "size_mib": args.size / MIB,
        "per_connection_limit_mib_s": args.per_conn_bps as f64 / MIB as f64,
        "seconds": round(run.seconds, 3),
        "mib_per_s": round(args.size as f64 / MIB as f64 / run.seconds, 2),
        "engine_verified": outcome.as_ref().and_then(|o| o.verified).map(|v| v.label()),
        "strategy": outcome.as_ref().and_then(|o| o.strategy).map(|s| format!("{s:?}")),
        "blake3_matches": true,
        "independent_hash_seconds": round(hash_seconds, 3),
        "connections_peak_engine": outcome.as_ref().map(|o| o.connections_peak),
        "connections_peak_seen_by_server": srv.state.peak_active.load(Ordering::Relaxed),
        "connections_settled": run.conn_settled,
        "connections_timeline": run.timeline_json(),
        "process_cpu_seconds": round(run.cpu_seconds, 2),
        "process_peak_working_set_mib": mib(stats.peak_working_set),
    }))
}

pub async fn run(scratch: &Path, args: HttpArgs) -> Res<()> {
    require_space(scratch, args.size * 2)?;
    let data = PatternData::new(args.size, 0x5EED_0001);
    let expected = {
        let d = data.clone();
        tokio::task::spawn_blocking(move || d.blake3()).await?
    };
    let srv = HttpSrv::start(data.clone(), args.per_conn_bps).await?;
    let mut medians = vec![];
    for variant in &args.variants {
        let (mut secs, mut rates, mut cpu, mut settled) = (vec![], vec![], vec![], vec![]);
        for i in 0..args.runs {
            let mut v = one_download(scratch, &srv, &args, *variant, &expected).await?;
            v["run"] = json!(i + 1);
            secs.push(v["seconds"].as_f64().unwrap_or(0.0));
            rates.push(v["mib_per_s"].as_f64().unwrap_or(0.0));
            cpu.push(v["process_cpu_seconds"].as_f64().unwrap_or(0.0));
            settled.push(v["connections_settled"].as_f64().unwrap_or(0.0));
            emit(v);
        }
        medians.push((variant.name(), median(&rates)));
        emit(json!({
            "scenario": args.scenario,
            "variant": variant.name(),
            "summary": {
                "seconds": summary(&secs),
                "mib_per_s": summary(&rates),
                "process_cpu_seconds": summary(&cpu),
                "connections_settled": summary(&settled),
            },
        }));
    }
    if let Some((_, single)) = medians.iter().find(|(n, _)| *n == "single") {
        for (name, rate) in medians.iter().filter(|(n, _)| *n != "single") {
            emit(json!({
                "scenario": args.scenario,
                "speed_up_over_single": { "variant": name, "ratio_of_medians": round(rate / single, 2) },
            }));
        }
    }
    if args.diagnose {
        diagnose(scratch, &srv, &data).await?;
    }
    Ok(())
}

/// What bounds a loopback download: the server and client alone (nothing
/// written), and the scratch disk alone (nothing downloaded).
async fn diagnose(scratch: &Path, srv: &HttpSrv, data: &PatternData) -> Res<()> {
    for conns in [1u64, 4, 16] {
        let backend = Arc::new(HttpBackend::new(&srv.url, HttpOptions::default())?);
        let path = VPath::root();
        backend.stat(&path).await?;
        let cpu0 = self_stats().cpu_seconds;
        let started = Instant::now();
        let piece = data.size / conns;
        let mut tasks = tokio::task::JoinSet::new();
        for i in 0..conns {
            let (b, p) = (backend.clone(), path.clone());
            // Start at 1 so the kept probe response is not reused; the first byte is skipped.
            let range = (i * piece).max(1)..if i == conns - 1 { data.size } else { (i + 1) * piece };
            tasks.spawn(async move {
                let mut s = b.read_range(&p, range, &VersionPin::none()).await?;
                let mut n = 0u64;
                while let Some(c) = s.next().await {
                    n += c?.len() as u64;
                }
                Ok::<u64, ls_vfs::Error>(n)
            });
        }
        let mut total = 0;
        while let Some(r) = tasks.join_next().await {
            total += r??;
        }
        let secs = started.elapsed().as_secs_f64();
        emit(json!({
            "scenario": "http-loopback",
            "diagnostic": "network-only (server and HTTP client, bytes discarded)",
            "connections": conns,
            "mib_per_s": round(total as f64 / MIB as f64 / secs, 1),
            "process_cpu_seconds": round(self_stats().cpu_seconds - cpu0, 2),
        }));
    }
    let file = scratch.join("disk-probe.bin");
    let d = data.clone();
    let f2 = file.clone();
    let started = Instant::now();
    tokio::task::spawn_blocking(move || d.write_file(&f2)).await??;
    let write_secs = started.elapsed().as_secs_f64();
    let f2 = file.clone();
    let (_, hash_secs) = tokio::task::spawn_blocking(move || hash_file(&f2)).await??;
    std::fs::remove_file(&file)?;
    emit(json!({
        "scenario": "http-loopback",
        "diagnostic": "disk-only (one sequential writer, 1 MiB writes, flushed to disk at the end)",
        "write_mib_per_s": round(data.size as f64 / MIB as f64 / write_secs, 1),
        "read_and_blake3_mib_per_s": round(data.size as f64 / MIB as f64 / hash_secs, 1),
    }));
    Ok(())
}
