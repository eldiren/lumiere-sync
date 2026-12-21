//! Lock files (SYNC-14): one per root folder, so two instances never
//! synchronize the same target at once.
//!
//! The lock is a small file in the root of each writable side. A side that is
//! read-only, or whose root does not exist yet, is locked by a file in the
//! local state folder instead. Each lock names its owner and carries a
//! heartbeat; a lock whose heartbeat stopped is stale and is taken over.
//!
//! Remote storage has no atomic "create if absent", so two instances starting
//! within the same moment can both believe they hold the lock. The lock is
//! re-read after writing, which narrows that window to the time of one request.

use crate::compare::now_ms;
use crate::error::{LockHeld, Result, SyncError};
use bytes::Bytes;
use ls_engine::Location;
use ls_vfs::{DeleteItem, DynBackend, ErrorKind, VPath, WriteOptions};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

/// Name of the lock file in a root folder.
pub const LOCK_FILE_NAME: &str = ".lumiere-sync.lock";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockInfo {
    /// Who holds the lock, e.g. `Lumiere Sync on OFFICE-PC`.
    pub owner: String,
    /// Distinguishes two holders with the same owner text.
    pub token: String,
    pub acquired_ms: i64,
    pub heartbeat_ms: i64,
}

#[derive(Debug, Clone)]
pub struct LockOptions {
    pub owner: String,
    /// A lock whose heartbeat is older than this is stale.
    pub stale_after_secs: u64,
    /// How often [`crate::run`] refreshes the heartbeat.
    pub heartbeat_secs: u64,
    /// Where locks for read-only or missing roots live. Without it such sides are not locked.
    pub state_dir: Option<PathBuf>,
    /// The clock, for tests.
    pub now_ms: Option<i64>,
}

impl Default for LockOptions {
    fn default() -> Self {
        Self { owner: "Lumiere Sync".into(), stale_after_secs: 120, heartbeat_secs: 30, state_dir: None, now_ms: None }
    }
}

enum Place {
    InRoot { backend: DynBackend, path: VPath, label: String },
    Keyed { file: PathBuf, label: String },
}

impl Place {
    fn label(&self) -> &str {
        match self {
            Place::InRoot { label, .. } | Place::Keyed { label, .. } => label,
        }
    }
    async fn read(&self) -> Result<Option<Vec<u8>>> {
        match self {
            Place::InRoot { backend, path, .. } => match ls_vfs::read_all(backend.as_ref(), path).await {
                Ok(b) => Ok(Some(b)),
                Err(e) if e.kind == ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e.into()),
            },
            Place::Keyed { file, .. } => match std::fs::read(file) {
                Ok(b) => Ok(Some(b)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(SyncError::Storage(e.into())),
            },
        }
    }
    async fn write(&self, data: Vec<u8>) -> Result<()> {
        match self {
            Place::InRoot { backend, path, .. } => {
                let opts = WriteOptions { overwrite: true, ..Default::default() };
                ls_vfs::write_all(backend.as_ref(), path, Bytes::from(data), opts).await?;
            }
            Place::Keyed { file, .. } => {
                let io = |e: std::io::Error| SyncError::Storage(e.into());
                if let Some(dir) = file.parent() {
                    std::fs::create_dir_all(dir).map_err(io)?;
                }
                std::fs::write(file, data).map_err(io)?;
            }
        }
        Ok(())
    }
    async fn remove(&self) {
        match self {
            Place::InRoot { backend, path, .. } => {
                let _ = backend.delete(&[DeleteItem::file(path.clone())]).await;
            }
            Place::Keyed { file, .. } => {
                let _ = std::fs::remove_file(file);
            }
        }
    }
}

/// One root to lock.
pub struct LockTarget<'a> {
    pub backend: &'a DynBackend,
    pub location: &'a Location,
    /// The root folder exists (a missing root is never created just to hold a lock).
    pub root_exists: bool,
}

/// Held locks. Call [`SyncLock::release`] when done; a lock that is not
/// released goes stale after `stale_after_secs` and is then taken over.
pub struct SyncLock {
    places: Vec<Place>,
    info: LockInfo,
}

fn fnv64(s: &str) -> u64 {
    s.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3))
}

fn new_token() -> String {
    static N: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("{:x}-{:x}-{:x}", std::process::id(), nanos, N.fetch_add(1, Ordering::Relaxed))
}

impl SyncLock {
    /// Lock every target, or none: if one is held by someone else the ones
    /// already taken are released and [`SyncError::Locked`] says who holds it.
    pub async fn acquire(targets: &[LockTarget<'_>], opts: &LockOptions) -> Result<SyncLock> {
        let now = opts.now_ms.unwrap_or_else(now_ms);
        let info = LockInfo { owner: opts.owner.clone(), token: new_token(), acquired_ms: now, heartbeat_ms: now };
        let mut lock = SyncLock { places: Vec::new(), info };
        for t in targets {
            let label = t.location.to_string();
            let place = if t.root_exists && t.backend.capabilities().writable {
                Place::InRoot { backend: t.backend.clone(), path: t.location.path.join(LOCK_FILE_NAME)?, label }
            } else if let Some(dir) = &opts.state_dir {
                let key =
                    fnv64(&format!("{}|{}", t.backend.endpoint_id(), t.backend.full_path(&t.location.path).as_str()));
                Place::Keyed { file: dir.join("locks").join(format!("{key:016x}.lock")), label }
            } else {
                continue;
            };
            if let Err(e) = lock.take(&place, opts, now).await {
                lock.release().await;
                return Err(e);
            }
            lock.places.push(place);
        }
        Ok(lock)
    }

    async fn take(&self, place: &Place, opts: &LockOptions, now: i64) -> Result<()> {
        let stale_ms = (opts.stale_after_secs as i64).saturating_mul(1000);
        let held_by_other = |bytes: &[u8]| -> Option<LockInfo> {
            // A lock that cannot be read is treated as abandoned.
            let other: LockInfo = serde_json::from_slice(bytes).ok()?;
            (other.token != self.info.token && now - other.heartbeat_ms < stale_ms).then_some(other)
        };
        let refuse = |other: LockInfo| {
            SyncError::Locked(LockHeld {
                place: place.label().to_string(),
                owner: other.owner,
                since_ms: other.acquired_ms,
                heartbeat_ms: other.heartbeat_ms,
            })
        };
        if let Some(other) = place.read().await?.as_deref().and_then(held_by_other) {
            return Err(refuse(other));
        }
        place.write(self.payload()).await?;
        // Someone else may have written at the same moment: the last writer keeps the lock.
        if let Some(other) = place.read().await?.as_deref().and_then(held_by_other) {
            return Err(refuse(other));
        }
        Ok(())
    }

    fn payload(&self) -> Vec<u8> {
        serde_json::to_vec(&self.info).unwrap_or_default()
    }

    pub fn info(&self) -> &LockInfo {
        &self.info
    }

    /// Number of places that are locked (a side without a place to lock is skipped).
    pub fn held(&self) -> usize {
        self.places.len()
    }

    /// Show that the holder is still alive.
    pub async fn heartbeat(&mut self, now: Option<i64>) {
        self.info.heartbeat_ms = now.unwrap_or_else(now_ms);
        let data = self.payload();
        for p in &self.places {
            let _ = p.write(data.clone()).await;
        }
    }

    /// Remove the lock files that are still ours.
    pub async fn release(&mut self) {
        for p in std::mem::take(&mut self.places) {
            let ours = match p.read().await {
                Ok(Some(b)) => {
                    serde_json::from_slice::<LockInfo>(&b).map(|i| i.token == self.info.token).unwrap_or(false)
                }
                _ => false,
            };
            if ours {
                p.remove().await;
            }
        }
    }
}
