//! Errors of the synchronization crate.

use crate::guard::GuardStop;

/// Another instance holds the lock on a folder (SYNC-14).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockHeld {
    /// Where the lock is, e.g. `backup:photos`.
    pub place: String,
    pub owner: String,
    pub since_ms: i64,
    pub heartbeat_ms: i64,
}

impl std::fmt::Display for LockHeld {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} is being synchronized by {}. Wait for it to finish, then try again.", self.place, self.owner)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SyncError {
    /// A storage operation failed.
    #[error("{0}")]
    Storage(#[from] ls_vfs::Error),
    /// The job description is not usable.
    #[error("{0}")]
    Config(String),
    /// The state database could not be read or written.
    #[error("the synchronization database could not be used: {0}")]
    State(String),
    #[error("{0}")]
    Locked(LockHeld),
    /// A safety guard stopped the run (SYNC-8); the CLI maps this to exit code 4.
    #[error("{0}")]
    Guard(GuardStop),
    #[error("the synchronization was cancelled")]
    Cancelled,
    /// A file from another program could not be imported.
    #[error("{0}")]
    Import(String),
}

pub type Result<T> = std::result::Result<T, SyncError>;

impl From<rusqlite::Error> for SyncError {
    fn from(e: rusqlite::Error) -> Self {
        SyncError::State(e.to_string())
    }
}
