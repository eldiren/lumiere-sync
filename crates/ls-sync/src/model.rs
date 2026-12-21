//! The description of a synchronization job and the `jobs.toml` file (SYNC-1, SYNC-13).

use crate::error::{Result, SyncError};
use crate::guard::GuardLimits;
use crate::schedule::Automation;
use ls_engine::Location;
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Two folders kept in step.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FolderPair {
    pub left: Location,
    pub right: Location,
}

impl FolderPair {
    pub fn new(left: Location, right: Location) -> Self {
        Self { left, right }
    }
}

/// One side of a folder pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Side {
    Left,
    Right,
}

impl Side {
    pub fn other(self) -> Side {
        match self {
            Side::Left => Side::Right,
            Side::Right => Side::Left,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Side::Left => "left",
            Side::Right => "right",
        }
    }
}

impl std::fmt::Display for Side {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Which side an item is brought in line with the other.
///
/// `Right` means "make the right side match the left": a file that exists only
/// on the left is copied to the right, and a file that exists only on the right
/// is deleted there. `Left` is the mirror image. `Both` keeps both versions of
/// a conflicting file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Direction {
    #[default]
    None,
    Left,
    Right,
    Both,
}

/// SYNC-1 Custom mode: what to do for each kind of difference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct CustomActions {
    pub left_only: Direction,
    pub right_only: Direction,
    pub left_newer: Direction,
    pub right_newer: Direction,
    /// Same time but different size, or different content.
    pub different: Direction,
}

/// SYNC-1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    /// Changes and deletions travel both ways.
    #[default]
    TwoWay,
    /// Make the right side match the left.
    Mirror,
    /// Copy new and changed files to the right; never delete.
    Update,
    Custom(CustomActions),
}

impl Mode {
    pub fn label(&self) -> &'static str {
        match self {
            Mode::TwoWay => "Two-way",
            Mode::Mirror => "Mirror",
            Mode::Update => "Update",
            Mode::Custom(_) => "Custom",
        }
    }
}

/// SYNC-2.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CompareBy {
    #[default]
    TimeAndSize,
    Size,
    Content,
}

/// A point in time for the date filters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TimeRule {
    /// This many days before the comparison starts.
    Days(u32),
    /// Milliseconds since the Unix epoch.
    UnixMs(i64),
}

impl TimeRule {
    pub fn resolve(self, now_ms: i64) -> i64 {
        match self {
            TimeRule::Days(d) => now_ms - i64::from(d) * 86_400_000,
            TimeRule::UnixMs(ms) => ms,
        }
    }
}

/// SYNC-12. Patterns are matched against the path relative to the pair's root,
/// with `/` separators, ignoring letter case. `*` matches any run of characters
/// including `/`; `?` one character. A pattern ending in `/` matches folders
/// only. A pattern that matches a folder covers everything inside it.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct Filters {
    /// Empty means "everything".
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_size: Option<u64>,
    /// Keep only files modified at or after this time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub newer_than: Option<TimeRule>,
    /// Keep only files modified at or before this time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub older_than: Option<TimeRule>,
}

/// SYNC-10: which old versions to keep in the versions folder. A version is
/// removed when it is older than `max_age_days` (but the newest `min_count`
/// always stay), or when more than `max_count` versions of the file exist.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct Retention {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_age_days: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_count: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_count: Option<u32>,
}

impl Retention {
    pub fn is_unlimited(&self) -> bool {
        self.max_age_days.is_none() && self.max_count.is_none()
    }
}

/// SYNC-10: what happens to files the synchronization deletes or replaces.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DeletionPolicy {
    /// The recycle bin where the storage has one; elsewhere deletion is permanent.
    #[default]
    RecycleBin,
    /// Deleted and replaced files are moved into `folder` under a dated name.
    Versioning {
        folder: Location,
        #[serde(default)]
        keep: Retention,
    },
    Permanent,
}

/// SYNC-11.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ConflictRule {
    /// Leave the item alone until the user decides.
    #[default]
    Ask,
    KeepNewer,
    /// Rename the right-hand copy with a "conflict" suffix and keep both on both sides.
    KeepBoth,
}

fn default_tolerance() -> u32 {
    2
}
fn yes() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct SyncJob {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default)]
    pub mode: Mode,
    #[serde(default)]
    pub compare: CompareBy,
    /// SYNC-3: modification times this close count as equal.
    #[serde(default = "default_tolerance")]
    pub time_tolerance_secs: u32,
    /// SYNC-3: also treat times exactly one hour apart as equal (daylight saving on FAT).
    #[serde(default)]
    pub ignore_one_hour_shift: bool,
    #[serde(default)]
    pub conflicts: ConflictRule,
    /// SYNC-4: also keep a copy of the state in a hidden file in the left folder.
    #[serde(default)]
    pub state_beside_data: bool,
    /// SYNC-5.
    #[serde(default = "yes")]
    pub detect_moves: bool,
    /// VFS-6: replace characters the other side does not allow with look-alikes
    /// (reversibly). When off, such files are reported and left alone.
    #[serde(default = "yes")]
    pub substitute_illegal_names: bool,
    #[serde(default)]
    pub deleted: DeletionPolicy,
    #[serde(default)]
    pub filters: Filters,
    /// SYNC-8 limits for this job.
    #[serde(default)]
    pub guard: GuardLimits,
    #[serde(default)]
    pub automation: Automation,
    pub pairs: Vec<FolderPair>,
}

impl SyncJob {
    pub fn new(name: impl Into<String>, left: Location, right: Location, mode: Mode) -> Self {
        Self {
            name: name.into(),
            description: String::new(),
            mode,
            compare: CompareBy::default(),
            time_tolerance_secs: default_tolerance(),
            ignore_one_hour_shift: false,
            conflicts: ConflictRule::default(),
            state_beside_data: false,
            detect_moves: true,
            substitute_illegal_names: true,
            deleted: DeletionPolicy::default(),
            filters: Filters::default(),
            guard: GuardLimits::default(),
            automation: Automation::default(),
            pairs: vec![FolderPair::new(left, right)],
        }
    }

    pub fn tolerance_ms(&self) -> i64 {
        i64::from(self.time_tolerance_secs) * 1000
    }

    /// Problems that make the job unusable, in plain language.
    pub fn validate(&self) -> Result<()> {
        if self.name.trim().is_empty() {
            return Err(SyncError::Config("The job needs a name.".into()));
        }
        if self.pairs.is_empty() {
            return Err(SyncError::Config(format!("The job \"{}\" has no folder pair.", self.name)));
        }
        for p in &self.pairs {
            if p.left.remote == p.right.remote
                && (p.left.path.starts_with(&p.right.path) || p.right.path.starts_with(&p.left.path))
            {
                return Err(SyncError::Config(format!(
                    "In the job \"{}\", {} and {} overlap. Choose two separate folders.",
                    self.name, p.left, p.right
                )));
            }
        }
        crate::filter::FilterSet::compile(&self.filters, 0)?;
        Ok(())
    }
}

/// The newest `jobs.toml` layout this build understands.
pub const JOBS_VERSION: u32 = 1;

fn current_version() -> u32 {
    JOBS_VERSION
}

/// The `jobs.toml` file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Jobs {
    #[serde(default = "current_version")]
    pub version: u32,
    #[serde(default, rename = "job")]
    pub jobs: Vec<SyncJob>,
}

impl Default for Jobs {
    fn default() -> Self {
        Self { version: JOBS_VERSION, jobs: vec![] }
    }
}

#[derive(Deserialize)]
struct VersionOnly {
    #[serde(default)]
    version: Option<u32>,
}

impl Jobs {
    pub fn parse(text: &str) -> Result<Self> {
        let v: VersionOnly =
            toml::from_str(text).map_err(|e| SyncError::Config(format!("The jobs file is not valid: {e}")))?;
        let version = v.version.unwrap_or(JOBS_VERSION);
        if version > JOBS_VERSION {
            return Err(SyncError::Config(format!(
                "The jobs file was written by a newer version of Lumiere Sync (layout {version}; this version reads up to {JOBS_VERSION}). It was left untouched. Update the app to use it."
            )));
        }
        toml::from_str(text).map_err(|e| SyncError::Config(format!("The jobs file is not valid: {e}")))
    }

    pub fn to_toml(&self) -> Result<String> {
        toml::to_string_pretty(self).map_err(|e| SyncError::Config(format!("The jobs could not be saved: {e}")))
    }

    /// Load the file; a missing file is an empty list.
    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse(&text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(SyncError::Config(format!("{} could not be read: {e}", path.display()))),
        }
    }

    /// Save atomically: the old file stays intact until the new one is complete.
    pub fn save(&self, path: &Path) -> Result<()> {
        use std::io::Write;
        let text = self.to_toml()?;
        let fail = |e: std::io::Error| SyncError::Config(format!("{} could not be saved: {e}", path.display()));
        if let Some(dir) = path.parent()
            && !dir.as_os_str().is_empty()
        {
            std::fs::create_dir_all(dir).map_err(fail)?;
        }
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(format!(".{}.tmp", std::process::id()));
        let tmp = std::path::PathBuf::from(tmp);
        let written = (|| {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(text.as_bytes())?;
            f.sync_all()?;
            drop(f);
            std::fs::rename(&tmp, path)
        })();
        if let Err(e) = written {
            let _ = std::fs::remove_file(&tmp);
            return Err(fail(e));
        }
        Ok(())
    }

    pub fn find(&self, name: &str) -> Option<&SyncJob> {
        self.jobs
            .iter()
            .find(|j| j.name == name)
            .or_else(|| self.jobs.iter().find(|j| j.name.eq_ignore_ascii_case(name)))
    }

    /// Add the job, replacing one with the same name.
    pub fn upsert(&mut self, job: SyncJob) {
        match self.jobs.iter_mut().find(|j| j.name == job.name) {
            Some(j) => *j = job,
            None => self.jobs.push(job),
        }
    }

    pub fn remove(&mut self, name: &str) -> bool {
        let n = self.jobs.len();
        self.jobs.retain(|j| j.name != name);
        self.jobs.len() != n
    }
}
