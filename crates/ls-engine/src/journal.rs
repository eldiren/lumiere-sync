//! The journal: every job and item, durable across restarts (UI-7, REN-2).
//!
//! SQLite in WAL mode. Commits use `synchronous=NORMAL`: a power cut can lose
//! the last few commits but never corrupts the file, and every consumer
//! re-checks the real state of the world on resume, so an under-reporting
//! journal is safe (SAFE-2).

use crate::model::*;
use ls_vfs::{Entry, Error, ErrorKind, Result, VPath, ops::MoveMethod};
use rusqlite::{Connection, OptionalExtension, params};
use std::path::Path;
use std::sync::Mutex;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS jobs(
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  kind TEXT NOT NULL,
  label TEXT NOT NULL,
  state TEXT NOT NULL,
  spec TEXT NOT NULL,
  created_ms INTEGER NOT NULL,
  finished_ms INTEGER,
  error TEXT,
  scan_done INTEGER NOT NULL DEFAULT 0,
  move_method TEXT,
  position REAL NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS items(
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  job_id INTEGER NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
  phase INTEGER NOT NULL,
  op TEXT NOT NULL,
  src_remote TEXT, src_path TEXT,
  dst_remote TEXT, dst_path TEXT,
  size INTEGER NOT NULL DEFAULT 0,
  is_dir INTEGER NOT NULL DEFAULT 0,
  state TEXT NOT NULL DEFAULT 'queued',
  bytes_done INTEGER NOT NULL DEFAULT 0,
  error TEXT,
  resume TEXT,
  outcome TEXT,
  move_step INTEGER,
  method TEXT,
  src_entry TEXT,
  attempts INTEGER NOT NULL DEFAULT 0,
  expected TEXT
);
CREATE INDEX IF NOT EXISTS items_job_phase ON items(job_id, state, phase, id);
"#;

const SCHEMA_VERSION: i64 = 1;

pub struct Journal {
    db: Mutex<Connection>,
    /// The folder the journal file lives in; `None` for an in-memory journal.
    dir: Option<std::path::PathBuf>,
    /// Crash-test hook (spec §12.2). Never set outside tests.
    fault: std::sync::OnceLock<FaultHook>,
    dead: std::sync::atomic::AtomicBool,
}

/// What a crash-test hook wants done with the journal write it was shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaultAction {
    Continue,
    /// The process dies before this write reaches the journal.
    CrashBefore,
    /// The process dies right after this write.
    CrashAfter,
}

/// Called before every journal write with its name, e.g. `move-step:copied`.
pub type FaultHook = Box<dyn Fn(&str) -> FaultAction + Send + Sync>;

/// The message of every journal error after an injected crash.
pub const INJECTED_CRASH: &str = "journal: injected crash";

/// An item about to be journaled.
#[derive(Debug, Clone)]
pub struct NewItem {
    pub phase: i32,
    pub op: Op,
    pub src: Option<Location>,
    pub dst: Option<Location>,
    pub size: u64,
    pub is_dir: bool,
    pub method: Option<MoveMethod>,
    pub src_entry: Option<Entry>,
    pub expected: Option<Expected>,
    /// Pre-decided result (e.g. "symbolic link skipped").
    pub preset: Option<(ItemState, String)>,
}

impl NewItem {
    pub fn new(phase: i32, op: Op) -> Self {
        Self {
            phase,
            op,
            src: None,
            dst: None,
            size: 0,
            is_dir: false,
            method: None,
            src_entry: None,
            expected: None,
            preset: None,
        }
    }
    pub fn src(mut self, l: Location) -> Self {
        self.src = Some(l);
        self
    }
    pub fn dst(mut self, l: Location) -> Self {
        self.dst = Some(l);
        self
    }
    pub fn entry(mut self, e: &Entry) -> Self {
        self.size = e.size;
        self.src_entry = Some(e.clone());
        self
    }
}

/// A journaled item with everything needed to run it.
#[derive(Debug, Clone)]
pub struct ItemRow {
    pub view: ItemView,
    pub is_dir: bool,
    pub resume: Option<ls_xfer::ResumeState>,
    pub method: Option<MoveMethod>,
    pub src_entry: Option<Entry>,
    /// SYNC-6: what must still be true when the item runs.
    pub expected: Option<Expected>,
    pub attempts: u32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    pub total_items: u64,
    pub done_items: u64,
    pub failed_items: u64,
    pub skipped_items: u64,
    pub cancelled_items: u64,
    pub paused_items: u64,
    pub expired_items: u64,
    pub queued_items: u64,
    pub total_bytes: u64,
    pub done_bytes: u64,
}

fn db_err(e: rusqlite::Error) -> Error {
    let kind = match &e {
        rusqlite::Error::SqliteFailure(f, _) if f.code == rusqlite::ErrorCode::DiskFull => ErrorKind::NoSpace,
        _ => ErrorKind::Other,
    };
    Error::new(kind, format!("journal: {e}"))
}

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

fn method_str(m: MoveMethod) -> &'static str {
    match m {
        MoveMethod::NativeRename => "native",
        MoveMethod::PerObjectMove => "per-object",
        MoveMethod::ServerCopyDelete => "server-copy",
        MoveMethod::TransferDelete => "transfer",
    }
}
fn method_parse(s: &str) -> Option<MoveMethod> {
    Some(match s {
        "native" => MoveMethod::NativeRename,
        "per-object" => MoveMethod::PerObjectMove,
        "server-copy" => MoveMethod::ServerCopyDelete,
        "transfer" => MoveMethod::TransferDelete,
        _ => return None,
    })
}

fn loc(remote: Option<String>, path: Option<String>) -> Option<Location> {
    let path = path?;
    Some(Location { remote: remote.unwrap_or_default(), path: VPath::parse(&path).ok()? })
}

const ITEM_COLS: &str = "id, job_id, phase, op, src_remote, src_path, dst_remote, dst_path, size, is_dir, state, bytes_done, error, resume, outcome, move_step, method, src_entry, attempts, expected";

fn item_from(r: &rusqlite::Row<'_>) -> rusqlite::Result<ItemRow> {
    let resume: Option<String> = r.get(13)?;
    let outcome: Option<String> = r.get(14)?;
    let step: Option<i64> = r.get(15)?;
    let method: Option<String> = r.get(16)?;
    let src_entry: Option<String> = r.get(17)?;
    let expected: Option<String> = r.get(19)?;
    Ok(ItemRow {
        view: ItemView {
            id: r.get(0)?,
            job_id: r.get(1)?,
            phase: r.get(2)?,
            op: Op::parse(&r.get::<_, String>(3)?),
            src: loc(r.get(4)?, r.get(5)?),
            dst: loc(r.get(6)?, r.get(7)?),
            size: r.get::<_, i64>(8)? as u64,
            state: ItemState::parse(&r.get::<_, String>(10)?),
            bytes_done: r.get::<_, i64>(11)? as u64,
            error: r.get(12)?,
            outcome: outcome.and_then(|o| serde_json::from_str(&o).ok()),
            move_step: step.map(|s| MoveStep::from_u8(s as u8)),
        },
        is_dir: r.get::<_, i64>(9)? != 0,
        resume: resume.and_then(|s| serde_json::from_str(&s).ok()),
        method: method.as_deref().and_then(method_parse),
        src_entry: src_entry.and_then(|s| serde_json::from_str(&s).ok()),
        expected: expected.and_then(|s| serde_json::from_str(&s).ok()),
        attempts: r.get::<_, i64>(18)? as u32,
    })
}

impl Journal {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| Error::other(format!("cannot create {}: {e}", dir.display())))?;
        }
        let mut j = Self::init(Connection::open(path).map_err(db_err)?)?;
        j.dir = path.parent().map(|d| d.to_path_buf());
        Ok(j)
    }

    /// Where small files that belong beside the journal are kept.
    pub fn dir(&self) -> Option<&Path> {
        self.dir.as_deref()
    }

    pub fn in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory().map_err(db_err)?)
    }

    fn init(db: Connection) -> Result<Self> {
        db.busy_timeout(std::time::Duration::from_secs(10)).map_err(db_err)?;
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON;")
            .map_err(db_err)?;
        db.execute_batch(SCHEMA).map_err(db_err)?;
        // Journals from before SYNC-6 checks lack the column.
        if !db
            .prepare("SELECT 1 FROM pragma_table_info('items') WHERE name='expected'")
            .and_then(|mut s| s.exists([]))
            .map_err(db_err)?
        {
            db.execute_batch("ALTER TABLE items ADD COLUMN expected TEXT").map_err(db_err)?;
        }
        let v: Option<String> =
            db.query_row("SELECT value FROM meta WHERE key='schema'", [], |r| r.get(0)).optional().map_err(db_err)?;
        match v.and_then(|v| v.parse::<i64>().ok()) {
            None => {
                db.execute(
                    "INSERT OR REPLACE INTO meta(key,value) VALUES('schema',?1)",
                    params![SCHEMA_VERSION.to_string()],
                )
                .map_err(db_err)?;
            }
            Some(n) if n > SCHEMA_VERSION => {
                return Err(Error::other(format!(
                    "the journal was written by a newer version of Lumiere Sync (format {n}); this build understands {SCHEMA_VERSION}"
                )));
            }
            Some(_) => {}
        }
        Ok(Self { db: Mutex::new(db), dir: None, fault: Default::default(), dead: Default::default() })
    }

    /// Crash tests only: `hook` sees every write before it happens and may
    /// declare the process dead at that point. From then on every write is
    /// refused, as if the process had stopped there. Can be set once.
    pub fn set_fault_hook(&self, hook: FaultHook) {
        let _ = self.fault.set(hook);
    }

    /// One call per journal write. Does nothing unless a crash test installed a hook.
    fn gate(&self, what: &str, detail: &str) -> Result<()> {
        use std::sync::atomic::Ordering::SeqCst;
        let Some(hook) = self.fault.get() else { return Ok(()) };
        if self.dead.load(SeqCst) {
            return Err(Error::other(INJECTED_CRASH));
        }
        let point = if detail.is_empty() { what.to_string() } else { format!("{what}:{detail}") };
        match hook(&point) {
            FaultAction::Continue => Ok(()),
            FaultAction::CrashBefore => {
                self.dead.store(true, SeqCst);
                Err(Error::other(INJECTED_CRASH))
            }
            FaultAction::CrashAfter => {
                self.dead.store(true, SeqCst);
                Ok(())
            }
        }
    }

    /// After a crash or restart: nothing is running any more.
    /// Returns `(jobs to continue automatically, interrupted emulated moves)`.
    pub fn recover(&self) -> Result<(Vec<JobId>, Vec<JobId>)> {
        self.gate("recover", "")?;
        let db = self.db.lock().unwrap();
        db.execute("UPDATE items SET state='queued' WHERE state='running'", []).map_err(db_err)?;
        // A job that never finished scanning is scanned again from scratch: scanning changes nothing.
        db.execute("DELETE FROM items WHERE job_id IN (SELECT id FROM jobs WHERE scan_done=0)", []).map_err(db_err)?;
        let mut interrupted = vec![];
        let mut resume = vec![];
        {
            let mut st = db
                .prepare(
                    "SELECT j.id, j.kind,
                        EXISTS(SELECT 1 FROM items i WHERE i.job_id=j.id AND i.op='move-object'
                               AND (i.state='done' OR COALESCE(i.move_step,0)>0 OR i.attempts>0)),
                        EXISTS(SELECT 1 FROM items i WHERE i.job_id=j.id AND i.op='move-object' AND i.state='queued')
                     FROM jobs j WHERE j.state IN ('running','scanning','needs-attention') ORDER BY j.position, j.id",
                )
                .map_err(db_err)?;
            let rows = st
                .query_map([], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, bool>(2)?, r.get::<_, bool>(3)?))
                })
                .map_err(db_err)?;
            for row in rows {
                let (id, kind, touched, unfinished) = row.map_err(db_err)?;
                if kind == "move" && touched && unfinished {
                    interrupted.push(id);
                } else {
                    resume.push(id);
                }
            }
        }
        for id in &interrupted {
            db.execute("UPDATE jobs SET state='needs-attention' WHERE id=?1", params![id]).map_err(db_err)?;
        }
        for id in &resume {
            db.execute("UPDATE jobs SET state='queued' WHERE id=?1", params![id]).map_err(db_err)?;
        }
        Ok((resume, interrupted))
    }

    pub fn insert_job(&self, spec: &JobSpec) -> Result<JobId> {
        self.gate("insert-job", "")?;
        let db = self.db.lock().unwrap();
        let kind =
            serde_json::to_value(spec.kind).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default();
        let text = serde_json::to_string(spec).map_err(Error::other)?;
        let pos: f64 =
            db.query_row("SELECT COALESCE(MAX(position),0)+1 FROM jobs", [], |r| r.get(0)).map_err(db_err)?;
        db.execute(
            "INSERT INTO jobs(kind,label,state,spec,created_ms,position) VALUES(?1,?2,'queued',?3,?4,?5)",
            params![kind, spec.label, text, now_ms(), pos],
        )
        .map_err(db_err)?;
        Ok(db.last_insert_rowid())
    }

    fn job_row(db: &Connection, id: JobId) -> Result<Option<JobView>> {
        db.query_row(
            "SELECT id,label,state,spec,created_ms,finished_ms,error,scan_done,move_method,
                    (SELECT COUNT(*) FROM jobs q WHERE q.state='queued'
                       AND (q.position < jobs.position OR (q.position = jobs.position AND q.id < jobs.id)))
             FROM jobs WHERE id=?1",
            params![id],
            |r| {
                let spec: String = r.get(3)?;
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    spec,
                    r.get::<_, i64>(4)?,
                    r.get::<_, Option<i64>>(5)?,
                    r.get::<_, Option<String>>(6)?,
                    r.get::<_, bool>(7)?,
                    r.get::<_, Option<String>>(8)?,
                    r.get::<_, i64>(9)?,
                ))
            },
        )
        .optional()
        .map_err(db_err)?
        .map(|(id, label, state, spec, created_ms, finished_ms, error, scan_done, method, ahead)| {
            let spec: JobSpec = serde_json::from_str(&spec)
                .map_err(|e| Error::other(format!("journal: job {id} is unreadable: {e}")))?;
            let state = JobState::parse(&state);
            Ok(JobView {
                rolling_back: state == JobState::Running && error.as_deref() == Some(crate::moves::ROLLING_BACK),
                link_expired: false,
                queue_position: (state == JobState::Queued).then_some(ahead as u32 + 1),
                id,
                kind: spec.kind,
                label,
                state,
                created_ms,
                finished_ms,
                error,
                total_items: 0,
                done_items: 0,
                failed_items: 0,
                skipped_items: 0,
                total_bytes: 0,
                done_bytes: 0,
                scan_done,
                move_method: method.as_deref().and_then(method_parse),
                rate_bps: 0.0,
                spec,
            })
        })
        .transpose()
    }

    fn stats_of(db: &Connection, id: JobId) -> Result<Stats> {
        let mut st = db
            .prepare_cached("SELECT state, COUNT(*), COALESCE(SUM(size),0), COALESCE(SUM(bytes_done),0) FROM items WHERE job_id=?1 GROUP BY state")
            .map_err(db_err)?;
        let rows = st
            .query_map(params![id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)? as u64,
                    r.get::<_, i64>(2)? as u64,
                    r.get::<_, i64>(3)? as u64,
                ))
            })
            .map_err(db_err)?;
        let mut s = Stats::default();
        for row in rows {
            let (state, n, size, done) = row.map_err(db_err)?;
            s.total_items += n;
            s.total_bytes += size;
            match ItemState::parse(&state) {
                ItemState::Done => {
                    s.done_items += n;
                    s.done_bytes += size;
                }
                ItemState::Failed => {
                    s.failed_items += n;
                    s.done_bytes += done;
                }
                ItemState::Skipped => {
                    s.skipped_items += n;
                    s.total_bytes -= size;
                }
                ItemState::Cancelled => {
                    s.cancelled_items += n;
                    s.done_bytes += done;
                }
                ItemState::Paused => {
                    s.paused_items += n;
                    s.done_bytes += done;
                }
                ItemState::LinkExpired => {
                    s.expired_items += n;
                    s.done_bytes += done;
                }
                ItemState::Queued | ItemState::Running => {
                    s.queued_items += n;
                    s.done_bytes += done;
                }
            }
        }
        Ok(s)
    }

    pub fn stats(&self, id: JobId) -> Result<Stats> {
        Self::stats_of(&self.db.lock().unwrap(), id)
    }

    pub fn job(&self, id: JobId) -> Result<Option<JobView>> {
        let db = self.db.lock().unwrap();
        let Some(mut j) = Self::job_row(&db, id)? else { return Ok(None) };
        apply_stats(&mut j, &Self::stats_of(&db, id)?);
        Ok(Some(j))
    }

    /// The job without item totals (cheap).
    pub fn job_bare(&self, id: JobId) -> Result<Option<JobView>> {
        Self::job_row(&self.db.lock().unwrap(), id)
    }

    pub fn job_ids(&self) -> Result<Vec<JobId>> {
        let db = self.db.lock().unwrap();
        let mut st = db.prepare("SELECT id FROM jobs ORDER BY position, id").map_err(db_err)?;
        let ids = st
            .query_map([], |r| r.get(0))
            .map_err(db_err)?
            .collect::<rusqlite::Result<Vec<JobId>>>()
            .map_err(db_err)?;
        Ok(ids)
    }

    pub fn jobs(&self) -> Result<Vec<JobView>> {
        let mut out = vec![];
        for id in self.job_ids()? {
            if let Some(j) = self.job(id)? {
                out.push(j);
            }
        }
        Ok(out)
    }

    /// Queued jobs in queue order.
    pub fn queued_jobs(&self) -> Result<Vec<JobId>> {
        let db = self.db.lock().unwrap();
        let mut st = db.prepare("SELECT id FROM jobs WHERE state='queued' ORDER BY position, id").map_err(db_err)?;
        let ids = st
            .query_map([], |r| r.get(0))
            .map_err(db_err)?
            .collect::<rusqlite::Result<Vec<JobId>>>()
            .map_err(db_err)?;
        Ok(ids)
    }

    pub fn set_job_state(&self, id: JobId, state: JobState, error: Option<&str>) -> Result<()> {
        self.gate("job-state", state.as_str())?;
        let db = self.db.lock().unwrap();
        let finished = state.is_finished().then(now_ms);
        db.execute(
            "UPDATE jobs SET state=?2, error=?3, finished_ms=?4 WHERE id=?1",
            params![id, state.as_str(), error, finished],
        )
        .map_err(db_err)?;
        Ok(())
    }

    pub fn set_job_spec(&self, id: JobId, spec: &JobSpec) -> Result<()> {
        self.gate("job-spec", "")?;
        let text = serde_json::to_string(spec).map_err(Error::other)?;
        self.db
            .lock()
            .unwrap()
            .execute("UPDATE jobs SET spec=?2, label=?3 WHERE id=?1", params![id, text, spec.label])
            .map_err(db_err)?;
        Ok(())
    }

    pub fn set_job_label(&self, id: JobId, label: &str) -> Result<()> {
        self.gate("job-label", "")?;
        self.db.lock().unwrap().execute("UPDATE jobs SET label=?2 WHERE id=?1", params![id, label]).map_err(db_err)?;
        Ok(())
    }

    pub fn set_scan_done(&self, id: JobId, method: Option<MoveMethod>) -> Result<()> {
        self.gate("scan-done", "")?;
        self.db
            .lock()
            .unwrap()
            .execute("UPDATE jobs SET scan_done=1, move_method=?2 WHERE id=?1", params![id, method.map(method_str)])
            .map_err(db_err)?;
        Ok(())
    }

    /// Place `id` just before `before` in the queue (or last).
    pub fn reorder(&self, id: JobId, before: Option<JobId>) -> Result<()> {
        self.gate("reorder", "")?;
        let db = self.db.lock().unwrap();
        let pos: f64 = match before {
            Some(b) => {
                let at: f64 =
                    db.query_row("SELECT position FROM jobs WHERE id=?1", params![b], |r| r.get(0)).map_err(db_err)?;
                let prev: f64 = db
                    .query_row(
                        "SELECT COALESCE(MAX(position), ?2 - 1) FROM jobs WHERE position < ?2 AND id != ?1",
                        params![id, at],
                        |r| r.get(0),
                    )
                    .map_err(db_err)?;
                (prev + at) / 2.0
            }
            None => db.query_row("SELECT COALESCE(MAX(position),0)+1 FROM jobs", [], |r| r.get(0)).map_err(db_err)?,
        };
        db.execute("UPDATE jobs SET position=?2 WHERE id=?1", params![id, pos]).map_err(db_err)?;
        Ok(())
    }

    pub fn remove_job(&self, id: JobId) -> Result<()> {
        self.gate("remove-job", "")?;
        let db = self.db.lock().unwrap();
        db.execute("DELETE FROM items WHERE job_id=?1", params![id]).map_err(db_err)?;
        db.execute("DELETE FROM jobs WHERE id=?1", params![id]).map_err(db_err)?;
        Ok(())
    }

    pub fn clear_items(&self, job: JobId) -> Result<()> {
        self.gate("clear-items", "")?;
        self.db.lock().unwrap().execute("DELETE FROM items WHERE job_id=?1", params![job]).map_err(db_err)?;
        Ok(())
    }

    pub fn insert_items(&self, job: JobId, items: &[NewItem]) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        self.gate("insert-items", "")?;
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction().map_err(db_err)?;
        {
            let mut st = tx
                .prepare_cached(
                    "INSERT INTO items(job_id,phase,op,src_remote,src_path,dst_remote,dst_path,size,is_dir,state,error,move_step,method,src_entry,expected,bytes_done)
                     VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,0)",
                )
                .map_err(db_err)?;
            for it in items {
                let (state, error) = match &it.preset {
                    Some((s, e)) => (s.as_str(), Some(e.as_str())),
                    None => ("queued", None),
                };
                let entry = it.src_entry.as_ref().map(|e| serde_json::to_string(e).unwrap_or_default());
                st.execute(params![
                    job,
                    it.phase,
                    it.op.as_str(),
                    it.src.as_ref().map(|l| l.remote.as_str()),
                    it.src.as_ref().map(|l| l.path.as_str()),
                    it.dst.as_ref().map(|l| l.remote.as_str()),
                    it.dst.as_ref().map(|l| l.path.as_str()),
                    it.size as i64,
                    it.is_dir,
                    state,
                    error,
                    (it.op == Op::MoveObject).then_some(0i64),
                    it.method.map(method_str),
                    entry,
                    it.expected.as_ref().map(|e| serde_json::to_string(e).unwrap_or_default()),
                ])
                .map_err(db_err)?;
            }
        }
        tx.commit().map_err(db_err)
    }

    /// Phases that still have queued items, ascending.
    pub fn pending_phases(&self, job: JobId) -> Result<Vec<i32>> {
        let db = self.db.lock().unwrap();
        let mut st = db
            .prepare_cached("SELECT DISTINCT phase FROM items WHERE job_id=?1 AND state='queued' ORDER BY phase")
            .map_err(db_err)?;
        let v = st
            .query_map(params![job], |r| r.get(0))
            .map_err(db_err)?
            .collect::<rusqlite::Result<Vec<i32>>>()
            .map_err(db_err)?;
        Ok(v)
    }

    /// Queued items of one phase after `after`, in id order.
    pub fn next_items(&self, job: JobId, phase: i32, after: ItemId, limit: usize) -> Result<Vec<ItemRow>> {
        let db = self.db.lock().unwrap();
        let mut st = db
            .prepare_cached(&format!("SELECT {ITEM_COLS} FROM items WHERE job_id=?1 AND state='queued' AND phase=?2 AND id>?3 ORDER BY id LIMIT ?4"))
            .map_err(db_err)?;
        let v = st
            .query_map(params![job, phase, after, limit as i64], item_from)
            .map_err(db_err)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db_err)?;
        Ok(v)
    }

    pub fn item(&self, id: ItemId) -> Result<Option<ItemRow>> {
        let db = self.db.lock().unwrap();
        db.query_row(&format!("SELECT {ITEM_COLS} FROM items WHERE id=?1"), params![id], item_from)
            .optional()
            .map_err(db_err)
    }

    /// Items for display, in id order.
    pub fn items(&self, job: JobId, offset: u64, limit: u64) -> Result<Vec<ItemRow>> {
        let db = self.db.lock().unwrap();
        let mut st = db
            .prepare_cached(&format!("SELECT {ITEM_COLS} FROM items WHERE job_id=?1 ORDER BY id LIMIT ?3 OFFSET ?2"))
            .map_err(db_err)?;
        let v = st
            .query_map(params![job, offset as i64, limit as i64], item_from)
            .map_err(db_err)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db_err)?;
        Ok(v)
    }

    /// Items in one state (e.g. the failures of a job).
    pub fn items_in_state(&self, job: JobId, state: ItemState, limit: u64) -> Result<Vec<ItemRow>> {
        let db = self.db.lock().unwrap();
        let mut st = db
            .prepare_cached(&format!("SELECT {ITEM_COLS} FROM items WHERE job_id=?1 AND state=?2 ORDER BY id LIMIT ?3"))
            .map_err(db_err)?;
        let v = st
            .query_map(params![job, state.as_str(), limit as i64], item_from)
            .map_err(db_err)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db_err)?;
        Ok(v)
    }

    /// Emulated-move items that changed something, newest first (for roll back).
    pub fn moved_items(&self, job: JobId, before: ItemId, limit: usize) -> Result<Vec<ItemRow>> {
        let db = self.db.lock().unwrap();
        let mut st = db
            .prepare_cached(&format!(
                "SELECT {ITEM_COLS} FROM items WHERE job_id=?1 AND id<?2 AND op IN ('move-object','mkdir','rmdir','native-rename')
                 AND (state='done' OR COALESCE(move_step,0)>0 OR attempts>0) ORDER BY id DESC LIMIT ?3"
            ))
            .map_err(db_err)?;
        let v = st
            .query_map(params![job, before, limit as i64], item_from)
            .map_err(db_err)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db_err)?;
        Ok(v)
    }

    pub fn set_item_running(&self, id: ItemId) -> Result<()> {
        self.gate("item-running", "")?;
        self.db
            .lock()
            .unwrap()
            .execute("UPDATE items SET state='running', attempts=attempts+1, error=NULL WHERE id=?1", params![id])
            .map_err(db_err)?;
        Ok(())
    }

    pub fn finish_item(
        &self,
        id: ItemId,
        state: ItemState,
        error: Option<&str>,
        outcome: Option<&ItemOutcome>,
        bytes_done: Option<u64>,
        keep_resume: bool,
    ) -> Result<()> {
        self.gate("finish-item", state.as_str())?;
        let outcome = outcome.map(|o| serde_json::to_string(o).unwrap_or_default());
        let db = self.db.lock().unwrap();
        db.execute(
            "UPDATE items SET state=?2, error=?3, outcome=COALESCE(?4,outcome), bytes_done=COALESCE(?5,bytes_done),
                    resume=CASE WHEN ?6 THEN resume ELSE NULL END WHERE id=?1",
            params![id, state.as_str(), error, outcome, bytes_done.map(|b| b as i64), keep_resume],
        )
        .map_err(db_err)?;
        Ok(())
    }

    /// SAFE-2: called only after the writer has synced these ranges.
    pub fn checkpoint_item(&self, id: ItemId, state: &ls_xfer::ResumeState) -> Result<()> {
        self.gate("checkpoint", "")?;
        let done: u64 = state.completed.iter().map(|r| r.end - r.start).sum();
        let text = serde_json::to_string(state).map_err(Error::other)?;
        self.db
            .lock()
            .unwrap()
            .execute("UPDATE items SET resume=?2, bytes_done=?3 WHERE id=?1", params![id, text, done as i64])
            .map_err(db_err)?;
        Ok(())
    }

    pub fn set_move_step(&self, id: ItemId, step: MoveStep) -> Result<()> {
        self.gate(
            "move-step",
            match step {
                MoveStep::Planned => "planned",
                MoveStep::Copied => "copied",
                MoveStep::Verified => "verified",
                MoveStep::SourceDeleted => "source-deleted",
                MoveStep::Done => "done",
            },
        )?;
        self.db
            .lock()
            .unwrap()
            .execute("UPDATE items SET move_step=?2 WHERE id=?1", params![id, step as u8 as i64])
            .map_err(db_err)?;
        Ok(())
    }

    pub fn set_item_dst(&self, id: ItemId, dst: &Location) -> Result<()> {
        self.gate("item-dst", "")?;
        self.db
            .lock()
            .unwrap()
            .execute(
                "UPDATE items SET dst_remote=?2, dst_path=?3 WHERE id=?1",
                params![id, dst.remote, dst.path.as_str()],
            )
            .map_err(db_err)?;
        Ok(())
    }

    pub fn set_item_size(&self, id: ItemId, size: u64) -> Result<()> {
        self.gate("item-size", "")?;
        self.db
            .lock()
            .unwrap()
            .execute("UPDATE items SET size=?2 WHERE id=?1", params![id, size as i64])
            .map_err(db_err)?;
        Ok(())
    }

    /// Change the state of every item of `job` currently in `from`. Returns how many changed.
    pub fn restate_items(&self, job: JobId, from: &[ItemState], to: ItemState, clear_resume: bool) -> Result<u64> {
        self.gate("restate-items", to.as_str())?;
        let db = self.db.lock().unwrap();
        let mut n = 0;
        for f in from {
            n += db
                .execute(
                    "UPDATE items SET state=?3, error=CASE WHEN ?3='queued' THEN NULL ELSE error END,
                            resume=CASE WHEN ?4 THEN NULL ELSE resume END,
                            bytes_done=CASE WHEN ?4 THEN 0 ELSE bytes_done END
                     WHERE job_id=?1 AND state=?2",
                    params![job, f.as_str(), to.as_str(), clear_resume],
                )
                .map_err(db_err)? as u64;
        }
        Ok(n)
    }

    pub fn restate_item(&self, id: ItemId, to: ItemState) -> Result<()> {
        self.gate("restate-item", to.as_str())?;
        self.db
            .lock()
            .unwrap()
            .execute(
                "UPDATE items SET state=?2, error=CASE WHEN ?2='queued' THEN NULL ELSE error END WHERE id=?1",
                params![id, to.as_str()],
            )
            .map_err(db_err)?;
        Ok(())
    }

    /// Bytes still to be written per destination remote, with one sample path each (SAFE-6).
    pub fn pending_bytes_by_dst(&self, job: JobId) -> Result<Vec<(Location, u64)>> {
        let db = self.db.lock().unwrap();
        let mut st = db
            .prepare_cached(
                "SELECT dst_remote, MIN(dst_path), COALESCE(SUM(MAX(size - bytes_done, 0)),0) FROM items
                 WHERE job_id=?1 AND state='queued' AND dst_path IS NOT NULL
                   AND (op='transfer' OR (op='move-object' AND method='transfer')) GROUP BY dst_remote",
            )
            .map_err(db_err)?;
        let rows = st
            .query_map(params![job], |r| {
                Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, i64>(2)? as u64))
            })
            .map_err(db_err)?;
        let mut out = vec![];
        for row in rows {
            let (remote, path, bytes) = row.map_err(db_err)?;
            if let Some(l) = loc(remote, path) {
                out.push((l, bytes));
            }
        }
        Ok(out)
    }

    /// Number and total size of the objects an emulated move will touch.
    pub fn move_objects(&self, job: JobId) -> Result<(u64, u64)> {
        let db = self.db.lock().unwrap();
        db.query_row(
            "SELECT COUNT(*), COALESCE(SUM(size),0) FROM items WHERE job_id=?1 AND op='move-object'",
            params![job],
            |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64)),
        )
        .map_err(db_err)
    }

    /// Unfinished items that left a partial file or upload behind.
    pub fn items_with_partials(&self, job: JobId) -> Result<Vec<ItemRow>> {
        let db = self.db.lock().unwrap();
        let mut st = db
            .prepare_cached(&format!("SELECT {ITEM_COLS} FROM items WHERE job_id=?1 AND resume IS NOT NULL AND state IN ('queued','paused','link-expired','failed')"))
            .map_err(db_err)?;
        let v = st
            .query_map(params![job], item_from)
            .map_err(db_err)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db_err)?;
        Ok(v)
    }

    /// Finished jobs, oldest first (history).
    pub fn finished_jobs(&self) -> Result<Vec<JobId>> {
        let db = self.db.lock().unwrap();
        let mut st = db
            .prepare(
                "SELECT id FROM jobs WHERE state IN ('done','partly-failed','failed','cancelled') ORDER BY finished_ms",
            )
            .map_err(db_err)?;
        let v = st
            .query_map([], |r| r.get(0))
            .map_err(db_err)?
            .collect::<rusqlite::Result<Vec<JobId>>>()
            .map_err(db_err)?;
        Ok(v)
    }
}

pub(crate) fn apply_stats(j: &mut JobView, s: &Stats) {
    j.total_items = s.total_items;
    j.done_items = s.done_items;
    j.failed_items = s.failed_items;
    j.skipped_items = s.skipped_items;
    j.total_bytes = s.total_bytes;
    j.done_bytes = s.done_bytes;
    j.link_expired = s.expired_items > 0;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_journal_without_the_expected_column_is_upgraded() {
        let dir = std::env::temp_dir().join(format!("lsync-journal-{}", std::process::id()));
        let file = dir.join("journal.sqlite");
        let job = {
            let j = Journal::open(&file).unwrap();
            let job = j.insert_job(&JobSpec::batch("old", vec![])).unwrap();
            j.db.lock().unwrap().execute_batch("ALTER TABLE items DROP COLUMN expected").unwrap();
            job
        };
        for _ in 0..2 {
            let j = Journal::open(&file).unwrap();
            let mut it = NewItem::new(0, Op::Delete);
            it.expected = Some(Expected { source: Some(Seen { size: 3, mtime_ms: None }), target: None });
            j.insert_items(job, &[it.clone()]).unwrap();
            assert_eq!(j.items(job, 0, 1).unwrap()[0].expected, it.expected);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
