//! Helpers shared by the scenarios: synthetic data, process counters,
//! statistics, scratch folders and the JSON lines every scenario prints.

use bytes::Bytes;
use ls_engine::{Engine, EngineSettings, Event, ItemOutcome, ItemView, JobId, JobSpec, JobState, JobView, Resolver};
use ls_xfer::Phase;
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

pub type Res<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub const MIB: u64 = 1 << 20;

/// Length of the repeating block the synthetic files are made of. Prime, so
/// a segment written at the wrong offset never lines up with the right bytes.
pub const PATTERN_LEN: usize = (1 << 20) + 7;

/// A file of any size without holding it in memory: byte `i` is
/// `pattern[i % PATTERN_LEN]`.
#[derive(Clone)]
pub struct PatternData {
    pattern: Bytes,
    pub size: u64,
}

impl PatternData {
    pub fn new(size: u64, seed: u64) -> Self {
        let mut v = vec![0u8; PATTERN_LEN];
        let mut x = seed | 1;
        for chunk in v.chunks_mut(8) {
            // xorshift64*: incompressible enough that nothing can cheat by compressing.
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            let bytes = x.wrapping_mul(0x2545_F491_4F6C_DD1D).to_le_bytes();
            chunk.copy_from_slice(&bytes[..chunk.len()]);
        }
        Self { pattern: Bytes::from(v), size }
    }

    /// Up to `max` bytes starting at `off`, without copying.
    pub fn chunk(&self, off: u64, max: usize) -> Bytes {
        let o = (off % PATTERN_LEN as u64) as usize;
        let left = self.size.saturating_sub(off).min(usize::MAX as u64) as usize;
        let n = max.min(PATTERN_LEN - o).min(left);
        self.pattern.slice(o..o + n)
    }

    /// BLAKE3 of the whole file, computed from the pattern.
    pub fn blake3(&self) -> String {
        let mut h = blake3::Hasher::new();
        let mut off = 0;
        while off < self.size {
            let c = self.chunk(off, PATTERN_LEN);
            h.update(&c);
            off += c.len() as u64;
        }
        h.finalize().to_hex().to_string()
    }

    pub fn write_file(&self, path: &Path) -> std::io::Result<()> {
        let mut f = std::fs::File::create(path)?;
        let mut off = 0;
        while off < self.size {
            let c = self.chunk(off, PATTERN_LEN);
            f.write_all(&c)?;
            off += c.len() as u64;
        }
        f.sync_all()
    }
}

/// BLAKE3 of a file on disk and the seconds it took.
pub fn hash_file(path: &Path) -> std::io::Result<(String, f64)> {
    let started = Instant::now();
    let mut f = std::fs::File::open(path)?;
    let mut h = blake3::Hasher::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok((h.finalize().to_hex().to_string(), started.elapsed().as_secs_f64()))
}

// ------------------------------------------------------------ process counters

#[derive(Debug, Clone, Copy, Default)]
pub struct ProcStats {
    pub working_set: u64,
    pub peak_working_set: u64,
    pub private_bytes: u64,
    /// User + kernel time of the whole process.
    pub cpu_seconds: f64,
}

#[cfg(windows)]
pub fn proc_stats_of(handle: *mut core::ffi::c_void) -> Option<ProcStats> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows_sys::Win32::System::Threading::GetProcessTimes;
    let ticks = |t: &FILETIME| (u64::from(t.dwHighDateTime) << 32 | u64::from(t.dwLowDateTime)) as f64 / 1e7;
    // SAFETY: the structures are plain data sized as passed, and the handle is
    // a live process handle owned by the caller.
    unsafe {
        let mut m: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
        let cb = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        if K32GetProcessMemoryInfo(handle, (&raw mut m).cast::<PROCESS_MEMORY_COUNTERS>(), cb) == 0 {
            return None;
        }
        let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
        let cpu = if GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user) != 0 {
            ticks(&kernel) + ticks(&user)
        } else {
            0.0
        };
        Some(ProcStats {
            working_set: m.WorkingSetSize as u64,
            peak_working_set: m.PeakWorkingSetSize as u64,
            private_bytes: m.PrivateUsage as u64,
            cpu_seconds: cpu,
        })
    }
}

/// Counters of this process. Zeros where the platform has no implementation.
pub fn self_stats() -> ProcStats {
    #[cfg(windows)]
    {
        // SAFETY: the pseudo handle of the current process is always valid.
        let h = unsafe { windows_sys::Win32::System::Threading::GetCurrentProcess() };
        proc_stats_of(h).unwrap_or_default()
    }
    #[cfg(not(windows))]
    {
        ProcStats::default()
    }
}

/// Counters of a child process started by this program.
pub fn child_stats(child: &std::process::Child) -> Option<ProcStats> {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        proc_stats_of(child.as_raw_handle().cast())
    }
    #[cfg(not(windows))]
    {
        let _ = child;
        None
    }
}

// ------------------------------------------------------------ numbers and output

pub fn mib(bytes: u64) -> f64 {
    round(bytes as f64 / MIB as f64, 1)
}

pub fn round(v: f64, digits: i32) -> f64 {
    let m = 10f64.powi(digits);
    (v * m).round() / m
}

/// Median, smallest and largest of the runs.
pub fn summary(values: &[f64]) -> Value {
    let mut v = values.to_vec();
    v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    if v.is_empty() {
        return Value::Null;
    }
    let median = if v.len() % 2 == 1 { v[v.len() / 2] } else { (v[v.len() / 2 - 1] + v[v.len() / 2]) / 2.0 };
    json!({ "median": round(median, 3), "min": round(v[0], 3), "max": round(v[v.len() - 1], 3), "runs": v.len() })
}

pub fn median(values: &[f64]) -> f64 {
    summary(values).get("median").and_then(Value::as_f64).unwrap_or(0.0)
}

/// One JSON document per line on standard output.
pub fn emit(v: Value) {
    println!("{v}");
}

// ------------------------------------------------------------ scratch space

/// Fails unless `dir` has room for `need` bytes plus a 10 GiB reserve.
pub fn require_space(dir: &Path, need: u64) -> Res<()> {
    std::fs::create_dir_all(dir)?;
    let free = fs4::available_space(dir)?;
    let reserve = 10 * 1024 * MIB;
    if free < need + reserve {
        return Err(format!(
            "not enough free space in the scratch folder: {} MiB free, {} MiB needed plus a 10 GiB reserve",
            free / MIB,
            need / MIB
        )
        .into());
    }
    Ok(())
}

pub fn fresh_dir(parent: &Path, name: &str) -> Res<PathBuf> {
    let p = parent.join(name);
    if p.exists() {
        std::fs::remove_dir_all(&p)?;
    }
    std::fs::create_dir_all(&p)?;
    Ok(p)
}

// ------------------------------------------------------------ running a job

/// What the engine reported while one job ran.
pub struct JobRun {
    pub view: JobView,
    pub items: Vec<ItemView>,
    pub seconds: f64,
    /// `(connections, seconds)` runs of the per-second connection count of
    /// the transfer phase, in order.
    pub conn_timeline: Vec<(usize, u32)>,
    /// The count that was held longest during the second half of the transfer.
    pub conn_settled: usize,
    pub cpu_seconds: f64,
}

impl JobRun {
    /// What the engine recorded for the first file it transferred.
    pub fn outcome(&self) -> Option<ItemOutcome> {
        self.items.iter().find_map(|i| i.outcome.clone())
    }
    pub fn timeline_json(&self) -> Value {
        Value::Array(self.conn_timeline.iter().map(|(c, s)| json!([c, s])).collect())
    }
}

pub fn open_engine(journal_dir: &Path, resolver: Arc<dyn Resolver>, settings: EngineSettings) -> Res<Engine> {
    std::fs::create_dir_all(journal_dir)?;
    let file = journal_dir.join("journal.sqlite");
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(journal_dir.join(format!("journal.sqlite{suffix}")));
    }
    Ok(Engine::open(ls_engine::Journal::open(&file)?, resolver, settings)?)
}

/// Submit `spec`, wait for it to finish, and record the connection counts the
/// engine reported in its progress events.
pub async fn run_job(engine: &Engine, spec: JobSpec) -> Res<JobRun> {
    let mut rx = engine.subscribe();
    let samples: Arc<Mutex<Vec<(f64, usize)>>> = Arc::default();
    let cpu0 = self_stats().cpu_seconds;
    let started = Instant::now();
    let collector = {
        let samples = samples.clone();
        tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(Event::Progress { progress, .. }) if progress.phase == Phase::Transferring => {
                        samples.lock().unwrap().push((started.elapsed().as_secs_f64(), progress.connections));
                    }
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        })
    };
    let id: JobId = engine.submit(spec).await?;
    let view = engine.wait(id).await?;
    let seconds = started.elapsed().as_secs_f64();
    let cpu_seconds = self_stats().cpu_seconds - cpu0;
    collector.abort();
    if view.state != JobState::Done {
        let failed = engine.failed_items(id, 3).unwrap_or_default();
        let first = failed.first().and_then(|i| i.error.clone()).unwrap_or_default();
        return Err(format!("job ended as {:?}: {} {first}", view.state, view.error.clone().unwrap_or_default()).into());
    }
    let items = engine.items(id, 0, 16)?;

    // Last value seen in each whole second.
    let samples = samples.lock().unwrap().clone();
    let mut per_second: Vec<usize> = vec![];
    for (t, c) in &samples {
        let s = *t as usize;
        if per_second.len() <= s {
            let last = per_second.last().copied().unwrap_or(*c);
            per_second.resize(s + 1, last);
        }
        per_second[s] = *c;
    }
    let mut timeline: Vec<(usize, u32)> = vec![];
    for c in &per_second {
        match timeline.last_mut() {
            Some((last, n)) if last == c => *n += 1,
            _ => timeline.push((*c, 1)),
        }
    }
    let second_half = &per_second[per_second.len() / 2..];
    let mut counts = std::collections::BTreeMap::<usize, usize>::new();
    for c in second_half {
        *counts.entry(*c).or_default() += 1;
    }
    let conn_settled = counts.iter().max_by_key(|(c, n)| (**n, **c)).map(|(c, _)| *c).unwrap_or(0);
    Ok(JobRun { view, items, seconds, conn_timeline: timeline, conn_settled, cpu_seconds })
}
