//! Folder synchronization for Lumiere Sync (spec §8).
//!
//! The flow is always the same: [`compare`] scans both sides of a folder pair
//! and classifies every path, [`plan`] turns that into a reviewable [`Plan`]
//! whose rows can be redirected, [`Plan::guard`] says whether a safety guard
//! would stop, and [`run`] carries the plan out through the engine and updates
//! the state database for the rows that completed. [`sync_job`] and
//! [`dry_run`] wrap those steps for the command line and scheduled runs.

pub mod compare;
pub mod error;
pub mod ffs;
pub mod filter;
pub mod guard;
pub mod lock;
pub mod model;
pub mod plan;
pub mod run;
pub mod schedule;
pub mod state;
mod time;

pub use compare::{
    Baseline, Blocked, Category, CompareOptions, Comparison, Diff, Meta, ProgressFn, ScanProgress, SideInfo, Stage,
    Unreadable, compare, no_progress, times_equal,
};
pub use error::{LockHeld, Result, SyncError};
pub use ffs::{FfsImport, RemoteNeeded, import_ffs, import_ffs_file};
pub use filter::FilterSet;
pub use guard::{GuardLimits, GuardStop};
pub use lock::{LOCK_FILE_NAME, LockInfo, LockOptions, LockTarget, SyncLock};
pub use model::{
    CompareBy, ConflictRule, CustomActions, DeletionPolicy, Direction, Filters, FolderPair, JOBS_VERSION, Jobs, Mode,
    Retention, Side, SyncJob, TimeRule,
};
pub use plan::{Operation, Plan, PlanRow, PlanSummary, Step, Totals, plan};
pub use run::{
    NAME_TAKEN, Problem, RunOptions, SyncReport, compare_pair, dry_run, plan_job, prune_versions, run, sync_job,
    versions_to_prune,
};
pub use schedule::{Automation, TimeOfDay, Trigger, Weekday};
pub use state::{STATE_FILE_NAME, SideState, StateDb, StateRow};
