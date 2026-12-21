//! Renaming a folder of objects where the storage has no folder rename
//! (spec §12.1 row 5): the engine moves object by object, and the counters of
//! the test backends prove that no object data went through the client.

use crate::s3_support;
use crate::util::*;
use ls_engine::{ConflictPolicy, Dest, EngineSettings, JobSpec, Location, MapResolver};
use ls_testkit::MemBackend;
use ls_vfs::{DynBackend, VPath};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

const REMOTE: &str = "store";
const OBJECT_BYTES: usize = 4096;

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    /// In-memory backend with native Storj's abilities: a server-side move per object.
    StorjLike,
    /// In-memory backend with S3's abilities: server-side copy, then delete.
    ObjectStore,
    /// The real S3 backend against the in-process S3 server of its tests.
    S3,
}

impl Kind {
    pub fn parse(s: &str) -> Res<Self> {
        Ok(match s {
            "storj-like" => Self::StorjLike,
            "object-store" => Self::ObjectStore,
            "s3" => Self::S3,
            _ => return Err(format!("unknown backend {s:?}: use storj-like, object-store or s3").into()),
        })
    }
    fn name(self) -> &'static str {
        match self {
            Self::StorjLike => "storj-like",
            Self::ObjectStore => "object-store",
            Self::S3 => "s3",
        }
    }
}

fn key(folder: &str, i: usize) -> String {
    format!("{folder}/d{:02}/object-{i:05}.bin", i % 20)
}

fn move_spec() -> Res<JobSpec> {
    let at = |p: &str| -> Res<Location> { Ok(Location::new(REMOTE, VPath::parse(p)?)) };
    Ok(JobSpec::mv(vec![at("old")?], Dest::Exact(at("new")?)).with(|o| {
        o.conflict = ConflictPolicy::Overwrite;
        o.non_interactive = true;
        // REN-10 asks before an emulated move of this size; a benchmark cannot answer.
        o.assume_yes = true;
    }))
}

async fn run_move(scratch: &Path, backend: DynBackend) -> Res<JobRun> {
    let resolver = MapResolver::new().with(REMOTE, backend);
    let engine = open_engine(&scratch.join("rename-journal"), Arc::new(resolver), EngineSettings::default())?;
    let run = run_job(&engine, move_spec()?).await?;
    engine.shutdown().await;
    Ok(run)
}

async fn mem_once(scratch: &Path, kind: Kind, objects: usize, latency_ms: u64) -> Res<Value> {
    let b = if kind == Kind::StorjLike { MemBackend::storj_like(REMOTE) } else { MemBackend::object_store(REMOTE) };
    let body = PatternData::new(OBJECT_BYTES as u64, 7).chunk(0, OBJECT_BYTES);
    for i in 0..objects {
        b.put(&key("old", i), body.clone());
    }
    if latency_ms > 0 {
        b.faults(|f| f.latency = Some(Duration::from_millis(latency_ms)));
    }
    let c = b.counters();
    let load = |a: &std::sync::atomic::AtomicU64| a.load(Ordering::Relaxed);
    let before =
        (load(&c.bytes_read), load(&c.bytes_written), load(&c.reads), load(&c.writes), load(&c.ops), load(&c.stats));
    let run = run_move(scratch, b.arc()).await?;
    let c = b.counters();
    let bytes_read = load(&c.bytes_read) - before.0;
    let bytes_written = load(&c.bytes_written) - before.1;
    let (reads, writes) = (load(&c.reads) - before.2, load(&c.writes) - before.3);
    let moved = (0..objects).filter(|i| b.exists(&key("new", *i)) && !b.exists(&key("old", *i))).count();
    if bytes_read != 0 || bytes_written != 0 || reads != 0 || writes != 0 {
        return Err(format!(
            "object data went through the client: {bytes_read} bytes read in {reads} reads, {bytes_written} bytes written in {writes} writes"
        )
        .into());
    }
    if moved != objects || b.paths().len() != objects {
        return Err(format!("{moved} of {objects} objects ended at the new name").into());
    }
    let ops = load(&c.ops) - before.4;
    Ok(json!({
        "seconds": round(run.seconds, 3),
        "objects_per_s": round(objects as f64 / run.seconds, 1),
        "object_bytes_read_by_client": bytes_read,
        "object_bytes_written_by_client": bytes_written,
        "server_side_moves": load(&c.renames),
        "server_side_copies": load(&c.copies),
        "objects_deleted": load(&c.deletes),
        "delete_calls": load(&c.delete_calls),
        "stat_calls": load(&c.stats) - before.5,
        "list_calls": load(&c.lists),
        "backend_requests": ops,
        "backend_requests_per_object": round(ops as f64 / objects as f64, 2),
        "move_method": run.view.move_method.map(|m| format!("{m:?}")),
        "process_cpu_seconds": round(run.cpu_seconds, 2),
    }))
}

async fn s3_once(scratch: &Path, objects: usize) -> Res<Value> {
    let server = s3_support::TestServer::start(&["bench"]).await;
    let body = PatternData::new(OBJECT_BYTES as u64, 7).chunk(0, OBJECT_BYTES);
    for i in 0..objects {
        server.s3.seed("bench", &key("old", i), body.clone());
    }
    let backend = server.backend(Some("bench")).await;
    server.s3.reset_calls();
    let run = run_move(scratch, Arc::new(backend)).await?;
    let calls = server.s3.state().calls.clone();
    let n = |op: &str| calls.get(op).copied().unwrap_or(0);
    let data_calls = n("GetObject") + n("PutObject") + n("UploadPart") + n("CreateMultipartUpload");
    if data_calls != 0 {
        return Err(format!("object data went through the client: {calls:?}").into());
    }
    let keys = server.s3.keys("bench");
    let moved = (0..objects).filter(|i| keys.binary_search(&key("new", *i)).is_ok()).count();
    if moved != objects || keys.len() != objects {
        return Err(format!("{moved} of {objects} objects ended at the new name ({} keys in all)", keys.len()).into());
    }
    let total: usize = calls.values().sum();
    Ok(json!({
        "seconds": round(run.seconds, 3),
        "objects_per_s": round(objects as f64 / run.seconds, 1),
        "get_object_calls": n("GetObject"),
        "put_and_upload_calls": n("PutObject") + n("UploadPart") + n("CreateMultipartUpload"),
        "copy_object_calls": n("CopyObject") + n("UploadPartCopy"),
        "delete_calls": n("DeleteObject") + n("DeleteObjects"),
        "head_object_calls": n("HeadObject"),
        "list_calls": n("ListObjectsV2"),
        "backend_requests": total,
        "backend_requests_per_object": round(total as f64 / objects as f64, 2),
        "move_method": run.view.move_method.map(|m| format!("{m:?}")),
        "process_cpu_seconds": round(run.cpu_seconds, 2),
    }))
}

pub async fn run(scratch: &Path, kind: Kind, objects: usize, latency_ms: u64, runs: usize) -> Res<()> {
    let mut secs = vec![];
    let mut per_object = 0.0;
    for i in 0..runs {
        let mut v = match kind {
            Kind::S3 => s3_once(scratch, objects).await?,
            _ => mem_once(scratch, kind, objects, latency_ms).await?,
        };
        secs.push(v["seconds"].as_f64().unwrap_or(0.0));
        per_object = v["backend_requests_per_object"].as_f64().unwrap_or(0.0);
        v["scenario"] = json!("rename");
        v["backend"] = json!(kind.name());
        v["objects"] = json!(objects);
        v["injected_delay_per_request_ms"] = json!(if kind == Kind::S3 { 0 } else { latency_ms });
        v["run"] = json!(i + 1);
        v["no_object_data_transferred"] = json!(true);
        emit(v);
    }
    emit(json!({
        "scenario": "rename",
        "backend": kind.name(),
        "objects": objects,
        "injected_delay_per_request_ms": if kind == Kind::S3 { 0 } else { latency_ms },
        "summary": { "seconds": summary(&secs), "backend_requests_per_object": per_object },
    }));
    Ok(())
}
