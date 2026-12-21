//! Safety guards (SYNC-8).

use crate::model::Side;
use serde::{Deserialize, Serialize};

/// SYNC-8 limits. The defaults are 50% of the files on a side, or 1,000 files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct GuardLimits {
    /// Stop when more than this share of a side's files would be deleted (0 turns the check off).
    pub max_delete_percent: u8,
    /// Stop when more than this many files would be deleted in total (0 turns the check off).
    pub max_delete_count: u64,
    /// Stop when a root folder is empty or missing and the run would delete
    /// something, or the pair was synchronized before.
    pub stop_on_empty_root: bool,
}

impl Default for GuardLimits {
    fn default() -> Self {
        Self { max_delete_percent: 50, max_delete_count: 1000, stop_on_empty_root: true }
    }
}

/// Why a run was stopped before changing anything.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum GuardStop {
    RootMissing { side: Side, place: String, deletions: u64 },
    RootEmpty { side: Side, place: String, deletions: u64 },
    TooManyDeletions { deletions: u64, limit: u64 },
    TooLargeShare { side: Side, deletions: u64, files: u64, limit_percent: u8 },
}

impl std::fmt::Display for GuardStop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let files = |n: u64| if n == 1 { "1 file".to_string() } else { format!("{n} files") };
        match self {
            GuardStop::RootMissing { side, place, deletions } => write!(
                f,
                "The {side} folder ({place}) was not found. If it is on a drive that is not connected, connect it and try again. Continuing would delete {} on the other side.",
                files(*deletions)
            ),
            GuardStop::RootEmpty { side, place, deletions } => write!(
                f,
                "The {side} folder ({place}) is empty. If that is unexpected, check that the right drive or account is connected. Continuing would delete {}.",
                files(*deletions)
            ),
            GuardStop::TooManyDeletions { deletions, limit } => write!(
                f,
                "This synchronization would delete {}, more than the limit of {limit}. Review the plan before continuing.",
                files(*deletions)
            ),
            GuardStop::TooLargeShare { side, deletions, files: total, limit_percent } => write!(
                f,
                "This synchronization would delete {} of the {total} on the {side} side, more than the limit of {limit_percent}%. Review the plan before continuing.",
                files(*deletions)
            ),
        }
    }
}
