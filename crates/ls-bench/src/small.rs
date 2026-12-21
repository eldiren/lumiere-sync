//! Where the time for a small file goes (finding under row 4 of
//! docs/PERFORMANCE.md: "about 9 ms per file on one connection").
//!
//! The same N small files are written several ways, so that the cost of
//! flushing each file, of the journal and of the engine itself can be read
//! off by subtraction. No network is involved: the source is in memory.

use crate::util::*;
use ls_backends::LocalBackend;
use ls_engine::{Dest, Engine, EngineSettings, JobSpec, Journal, Location, MapResolver};
use ls_testkit::MemBackend;
use ls_vfs::VPath;
use serde_json::json;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

fn raw(dir: &Path, files: usize, body: &[u8], flush: bool) -> Res<f64> {
    let t = Instant::now();
    for i in 0..files {
        let tmp = dir.join(format!("f{i:06}.bin.part"));
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(body)?;
        if flush {
            f.sync_all()?;
        }
        drop(f);
        std::fs::rename(&tmp, dir.join(format!("f{i:06}.bin")))?;
    }
    Ok(t.elapsed().as_secs_f64())
}

struct Probe {
    name: &'static str,
    /// Destination on the real disk (else in memory).
    disk: bool,
    /// Journal on the real disk (else in memory).
    journal_on_disk: bool,
    parallel: usize,
}

async fn engine_run(scratch: &Path, p: &Probe, files: usize, body: &bytes::Bytes) -> Res<f64> {
    let src = MemBackend::posix("src");
    for i in 0..files {
        src.put(&format!("in/d{:02}/f{i:06}.bin", i % 10), body.clone());
    }
    let out = fresh_dir(scratch, "small-out")?;
    let mem_dst = MemBackend::posix("dst");
    let dst: ls_vfs::DynBackend = if p.disk { Arc::new(LocalBackend::rooted(&out)) } else { mem_dst.arc() };
    let resolver = Arc::new(MapResolver::new().with("src", src.arc()).with("dst", dst));
    let settings = EngineSettings { parallel_small_files: p.parallel, ..EngineSettings::default() };
    let engine = if p.journal_on_disk {
        open_engine(&scratch.join("small-journal"), resolver, settings)?
    } else {
        Engine::open(Journal::in_memory()?, resolver, settings)?
    };
    let at = |r: &str, path: &str| -> Res<Location> { Ok(Location::new(r, VPath::parse(path)?)) };
    let mut spec = JobSpec::copy(vec![at("src", "in")?], Dest::Exact(at("dst", "out")?));
    spec.options.non_interactive = true;
    let run = run_job(&engine, spec).await?;
    if run.view.done_items < files as u64 {
        return Err(format!("{}: only {} of {files} items done", p.name, run.view.done_items).into());
    }
    engine.shutdown().await;
    let _ = std::fs::remove_dir_all(&out);
    Ok(run.seconds)
}

pub async fn run(scratch: &Path, files: usize, file_bytes: usize, runs: usize) -> Res<()> {
    let body = PatternData::new(file_bytes as u64, 11).chunk(0, file_bytes);
    let per_file_ms = |secs: f64| round(secs * 1000.0 / files as f64, 3);
    let report = |name: &str, secs: Vec<f64>| {
        let per: Vec<f64> = secs.iter().map(|s| per_file_ms(*s)).collect();
        emit(json!({ "scenario": "small-local", "probe": name, "files": files, "file_bytes": file_bytes,
            "summary": { "seconds": summary(&secs), "ms_per_file": summary(&per) } }));
    };
    for (name, flush) in [("raw: create, write, rename", false), ("raw: create, write, flush, rename", true)] {
        let mut secs = vec![];
        for _ in 0..runs {
            let dir = fresh_dir(scratch, "small-raw")?;
            secs.push(raw(&dir, files, &body, flush)?);
            std::fs::remove_dir_all(&dir)?;
        }
        report(name, secs);
    }
    let probes = [
        Probe {
            name: "engine: memory to memory, journal in memory, 1 at a time",
            disk: false,
            journal_on_disk: false,
            parallel: 1,
        },
        Probe {
            name: "engine: memory to memory, journal on disk, 1 at a time",
            disk: false,
            journal_on_disk: true,
            parallel: 1,
        },
        Probe {
            name: "engine: memory to disk, journal in memory, 1 at a time",
            disk: true,
            journal_on_disk: false,
            parallel: 1,
        },
        Probe {
            name: "engine: memory to disk, journal on disk, 1 at a time",
            disk: true,
            journal_on_disk: true,
            parallel: 1,
        },
        Probe {
            name: "engine: memory to disk, journal on disk, default (8 at a time)",
            disk: true,
            journal_on_disk: true,
            parallel: 8,
        },
    ];
    for p in &probes {
        let mut secs = vec![];
        for _ in 0..runs {
            secs.push(engine_run(scratch, p, files, &body).await?);
        }
        report(p.name, secs);
    }
    Ok(())
}
