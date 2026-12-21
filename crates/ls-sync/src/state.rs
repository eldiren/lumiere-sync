//! The state database (SYNC-4): what both sides looked like when they were
//! last known to be in step, keyed by folder pair and relative path.
//!
//! A row exists only for an item that was the same on both sides. That is what
//! lets a two-way sync tell "deleted here" (a row exists, one side is gone)
//! from "created there" (no row). With no rows, nothing is a deletion.

use crate::error::{Result, SyncError};
use crate::model::FolderPair;
use ls_vfs::{Backend, ErrorKind, VPath, WriteOptions};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::{Mutex, MutexGuard};

/// Name of the optional copy of the state kept in the left folder.
pub const STATE_FILE_NAME: &str = ".lumiere-sync.state";

const SCHEMA_VERSION: i64 = 1;

/// One side of an item as last synchronized.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SideState {
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtime_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_id: Option<String>,
    /// `kind:hex` when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checksum: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateRow {
    /// The matching key of the relative path (see `compare`).
    pub path: String,
    #[serde(default)]
    pub is_dir: bool,
    pub left: SideState,
    pub right: SideState,
}

#[derive(Serialize, Deserialize)]
struct Exported {
    version: i64,
    fold: bool,
    rows: Vec<StateRow>,
}

/// Rows of one pair in ascending path order.
pub(crate) trait StateCursor {
    fn next_row(&mut self) -> Result<Option<StateRow>>;
}

pub(crate) struct NoState;
impl StateCursor for NoState {
    fn next_row(&mut self) -> Result<Option<StateRow>> {
        Ok(None)
    }
}

struct RowsCursor<'a>(rusqlite::Rows<'a>);
impl StateCursor for RowsCursor<'_> {
    fn next_row(&mut self) -> Result<Option<StateRow>> {
        let Some(r) = self.0.next()? else { return Ok(None) };
        let side = |base: usize| -> rusqlite::Result<SideState> {
            Ok(SideState {
                size: r.get::<_, i64>(base)? as u64,
                mtime_ms: r.get(base + 1)?,
                file_id: r.get(base + 2)?,
                checksum: r.get(base + 3)?,
            })
        };
        Ok(Some(StateRow { path: r.get(0)?, is_dir: r.get(1)?, left: side(2)?, right: side(6)? }))
    }
}

pub struct StateDb {
    conn: Mutex<Connection>,
}

impl StateDb {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent()
            && !dir.as_os_str().is_empty()
        {
            std::fs::create_dir_all(dir).map_err(|e| SyncError::State(format!("{}: {e}", dir.display())))?;
        }
        Self::init(Connection::open(path)?)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version > SCHEMA_VERSION {
            return Err(SyncError::State(
                "it was written by a newer version of Lumiere Sync; update the app to use it".into(),
            ));
        }
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             CREATE TABLE IF NOT EXISTS pairs(
                 id INTEGER PRIMARY KEY,
                 left_loc TEXT NOT NULL,
                 right_loc TEXT NOT NULL,
                 fold INTEGER NOT NULL DEFAULT 0,
                 last_sync_ms INTEGER,
                 UNIQUE(left_loc, right_loc));
             CREATE TABLE IF NOT EXISTS entries(
                 pair INTEGER NOT NULL,
                 path TEXT NOT NULL,
                 is_dir INTEGER NOT NULL,
                 l_size INTEGER NOT NULL, l_mtime INTEGER, l_id TEXT, l_sum TEXT,
                 r_size INTEGER NOT NULL, r_mtime INTEGER, r_id TEXT, r_sum TEXT,
                 PRIMARY KEY(pair, path)) WITHOUT ROWID;
             PRAGMA user_version=1;",
        )?;
        Ok(Self { conn: Mutex::new(conn) })
    }

    fn db(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn loc_key(l: &ls_engine::Location) -> String {
        format!("{}|{}", l.remote, l.path.as_str())
    }

    /// The id of a pair, creating its record on first use. `fold` says whether
    /// paths are matched ignoring letter case; if that changed since the last
    /// run the stored keys no longer apply and the pair starts afresh.
    pub fn pair_id(&self, pair: &FolderPair, fold: bool) -> Result<i64> {
        let db = self.db();
        let (l, r) = (Self::loc_key(&pair.left), Self::loc_key(&pair.right));
        let found: Option<(i64, bool)> = db
            .query_row("SELECT id, fold FROM pairs WHERE left_loc=?1 AND right_loc=?2", params![l, r], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .optional()?;
        match found {
            Some((id, f)) if f == fold => Ok(id),
            Some((id, _)) => {
                db.execute("DELETE FROM entries WHERE pair=?1", params![id])?;
                db.execute("UPDATE pairs SET fold=?2 WHERE id=?1", params![id, fold])?;
                Ok(id)
            }
            None => {
                db.execute("INSERT INTO pairs(left_loc, right_loc, fold) VALUES(?1, ?2, ?3)", params![l, r, fold])?;
                Ok(db.last_insert_rowid())
            }
        }
    }

    /// Number of remembered items of a pair.
    pub fn count(&self, pair_id: i64) -> Result<u64> {
        let n: i64 =
            self.db().query_row("SELECT COUNT(*) FROM entries WHERE pair=?1", params![pair_id], |r| r.get(0))?;
        Ok(n as u64)
    }

    /// When the pair last finished a synchronization, if ever.
    pub fn last_sync_ms(&self, pair: &FolderPair) -> Result<Option<i64>> {
        let v: Option<Option<i64>> = self
            .db()
            .query_row(
                "SELECT last_sync_ms FROM pairs WHERE left_loc=?1 AND right_loc=?2",
                params![Self::loc_key(&pair.left), Self::loc_key(&pair.right)],
                |r| r.get(0),
            )
            .optional()?;
        Ok(v.flatten())
    }

    pub fn set_last_sync_ms(&self, pair_id: i64, ms: i64) -> Result<()> {
        self.db().execute("UPDATE pairs SET last_sync_ms=?2 WHERE id=?1", params![pair_id, ms])?;
        Ok(())
    }

    /// Run `f` with a cursor over the pair's rows in ascending path order.
    pub(crate) fn with_rows<R>(&self, pair_id: i64, f: impl FnOnce(&mut dyn StateCursor) -> Result<R>) -> Result<R> {
        let db = self.db();
        let mut st = db.prepare_cached(
            "SELECT path, is_dir, l_size, l_mtime, l_id, l_sum, r_size, r_mtime, r_id, r_sum
             FROM entries WHERE pair=?1 ORDER BY path",
        )?;
        let mut cur = RowsCursor(st.query(params![pair_id])?);
        f(&mut cur)
    }

    /// All rows of a pair (tests, export).
    pub fn rows(&self, pair_id: i64) -> Result<Vec<StateRow>> {
        self.with_rows(pair_id, |c| {
            let mut out = Vec::new();
            while let Some(r) = c.next_row()? {
                out.push(r);
            }
            Ok(out)
        })
    }

    pub fn get(&self, pair_id: i64, path: &str) -> Result<Option<StateRow>> {
        let db = self.db();
        let mut st = db.prepare_cached(
            "SELECT path, is_dir, l_size, l_mtime, l_id, l_sum, r_size, r_mtime, r_id, r_sum
             FROM entries WHERE pair=?1 AND path=?2",
        )?;
        let mut cur = RowsCursor(st.query(params![pair_id, path])?);
        cur.next_row()
    }

    /// Record and forget rows in one transaction.
    pub fn apply<'a>(
        &self,
        pair_id: i64,
        upserts: impl IntoIterator<Item = &'a StateRow>,
        deletes: impl IntoIterator<Item = &'a str>,
    ) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        {
            let mut del = tx.prepare_cached("DELETE FROM entries WHERE pair=?1 AND path=?2")?;
            for p in deletes {
                del.execute(params![pair_id, p])?;
            }
            let mut up = tx.prepare_cached(
                "INSERT OR REPLACE INTO entries(pair, path, is_dir, l_size, l_mtime, l_id, l_sum, r_size, r_mtime, r_id, r_sum)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            )?;
            for r in upserts {
                up.execute(params![
                    pair_id,
                    r.path,
                    r.is_dir,
                    r.left.size as i64,
                    r.left.mtime_ms,
                    r.left.file_id,
                    r.left.checksum,
                    r.right.size as i64,
                    r.right.mtime_ms,
                    r.right.file_id,
                    r.right.checksum,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Forget everything about a pair. The next two-way run treats it as a first run.
    pub fn forget_pair(&self, pair: &FolderPair) -> Result<()> {
        let db = self.db();
        let (l, r) = (Self::loc_key(&pair.left), Self::loc_key(&pair.right));
        db.execute(
            "DELETE FROM entries WHERE pair IN (SELECT id FROM pairs WHERE left_loc=?1 AND right_loc=?2)",
            params![l, r],
        )?;
        db.execute("DELETE FROM pairs WHERE left_loc=?1 AND right_loc=?2", params![l, r])?;
        Ok(())
    }

    /// Write the pair's state to the hidden file in the left folder.
    pub async fn export_beside(&self, pair_id: i64, fold: bool, left: &dyn Backend, left_root: &VPath) -> Result<()> {
        let doc = Exported { version: SCHEMA_VERSION, fold, rows: self.rows(pair_id)? };
        let bytes = serde_json::to_vec(&doc).map_err(|e| SyncError::State(e.to_string()))?;
        let path = left_root.join(STATE_FILE_NAME)?;
        let opts = WriteOptions { overwrite: true, ..Default::default() };
        ls_vfs::write_all(left, &path, bytes.into(), opts).await?;
        Ok(())
    }

    /// If nothing is remembered about the pair locally, load the copy kept
    /// beside the data. Returns whether rows were imported.
    pub async fn import_beside(&self, pair_id: i64, fold: bool, left: &dyn Backend, left_root: &VPath) -> Result<bool> {
        if self.count(pair_id)? > 0 {
            return Ok(false);
        }
        let path = left_root.join(STATE_FILE_NAME)?;
        let bytes = match ls_vfs::read_all(left, &path).await {
            Ok(b) => b,
            Err(e) if e.kind == ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        // A damaged or foreign file is ignored: the run then behaves like a first run.
        let Ok(doc) = serde_json::from_slice::<Exported>(&bytes) else { return Ok(false) };
        if doc.version > SCHEMA_VERSION || doc.fold != fold || doc.rows.is_empty() {
            return Ok(false);
        }
        self.apply(pair_id, doc.rows.iter(), std::iter::empty())?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ls_engine::Location;

    fn pair() -> FolderPair {
        let at = |r: &str, p: &str| Location::new(r, VPath::parse(p).unwrap());
        FolderPair::new(at("a", "x"), at("b", "y"))
    }

    fn row(path: &str, size: u64) -> StateRow {
        let s = SideState { size, mtime_ms: Some(5), file_id: Some("id".into()), checksum: None };
        StateRow { path: path.into(), is_dir: false, left: s.clone(), right: s }
    }

    #[test]
    fn rows_roundtrip_in_path_order() {
        let db = StateDb::open_in_memory().unwrap();
        let id = db.pair_id(&pair(), false).unwrap();
        assert_eq!(db.pair_id(&pair(), false).unwrap(), id);
        let rows = [row("b", 1), row("a/z", 2), row("a.txt", 3), row("a", 4)];
        db.apply(id, rows.iter(), std::iter::empty()).unwrap();
        let got: Vec<String> = db.rows(id).unwrap().into_iter().map(|r| r.path).collect();
        assert_eq!(got, ["a", "a.txt", "a/z", "b"]);
        assert_eq!(db.get(id, "a/z").unwrap().unwrap(), row("a/z", 2));
        db.apply(id, [row("b", 9)].iter(), ["a"]).unwrap();
        assert_eq!(db.count(id).unwrap(), 3);
        assert_eq!(db.get(id, "b").unwrap().unwrap().left.size, 9);
        // A change in case handling invalidates the stored keys.
        assert_eq!(db.pair_id(&pair(), true).unwrap(), id);
        assert_eq!(db.count(id).unwrap(), 0);
        db.forget_pair(&pair()).unwrap();
        assert_ne!(db.pair_id(&pair(), true).unwrap(), 0);
    }

    #[test]
    fn persists_and_refuses_newer_layout() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sub/state.sqlite");
        {
            let db = StateDb::open(&file).unwrap();
            let id = db.pair_id(&pair(), false).unwrap();
            db.apply(id, [row("k", 1)].iter(), std::iter::empty()).unwrap();
            db.set_last_sync_ms(id, 77).unwrap();
        }
        {
            let db = StateDb::open(&file).unwrap();
            let id = db.pair_id(&pair(), false).unwrap();
            assert_eq!(db.count(id).unwrap(), 1);
            assert_eq!(db.last_sync_ms(&pair()).unwrap(), Some(77));
            db.db().execute_batch("PRAGMA user_version=99").unwrap();
        }
        assert!(matches!(StateDb::open(&file), Err(SyncError::State(_))));
    }
}
