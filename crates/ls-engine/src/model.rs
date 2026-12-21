//! Types shared by the engine, the CLI and the UI.

use ls_vfs::{Entry, Error, ErrorKind, Result, VPath, ops::MoveMethod};
use ls_xfer::{Strategy, VerifyLevel, VerifyMode};
use serde::{Deserialize, Serialize};

pub type JobId = i64;
pub type ItemId = i64;

/// A place: a configured remote (empty name = this computer) and a path in it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Location {
    pub remote: String,
    pub path: VPath,
}

impl Location {
    pub fn new(remote: impl Into<String>, path: VPath) -> Self {
        Self { remote: remote.into(), path }
    }
    pub fn local(path: VPath) -> Self {
        Self { remote: String::new(), path }
    }
    pub fn is_local(&self) -> bool {
        self.remote.is_empty()
    }
    pub fn join(&self, child: &str) -> Result<Self> {
        Ok(Self { remote: self.remote.clone(), path: self.path.join(child)? })
    }
    pub fn parent(&self) -> Option<Self> {
        self.path.parent().map(|p| Self { remote: self.remote.clone(), path: p })
    }
    pub fn name(&self) -> &str {
        self.path.name()
    }

    /// CLI-1: `remote:path` as in rclone and scp. A single letter before the
    /// colon is a Windows drive, and anything without a remote is a local
    /// path resolved against the working directory.
    pub fn parse(s: &str) -> Result<Self> {
        if let Some((remote, rest)) = s.split_once(':') {
            let single_letter = remote.chars().count() == 1 && remote.chars().all(|c| c.is_ascii_alphabetic());
            let looks_remote =
                !remote.is_empty() && !single_letter && !remote.contains(['/', '\\']) && !rest.starts_with("//");
            if looks_remote {
                return Ok(Self { remote: remote.to_string(), path: VPath::parse(&rest.replace('\\', "/"))? });
            }
        }
        let abs = std::path::absolute(s).map_err(|e| Error::new(ErrorKind::InvalidPath, format!("{s}: {e}")))?;
        Ok(Self::local(ls_backends::LocalBackend::vpath_for(&abs)?))
    }
}

impl std::fmt::Display for Location {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.remote.is_empty() {
            if cfg!(windows) {
                write!(f, "{}", self.path.as_str().replace('/', "\\"))
            } else {
                write!(f, "/{}", self.path.as_str())
            }
        } else {
            write!(f, "{}:{}", self.remote, self.path.as_str())
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum JobKind {
    Copy,
    Move,
    Delete,
    Download,
    /// A prepared list of actions (synchronization).
    Batch,
}

/// UI-9: what to do when the destination exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ConflictPolicy {
    #[default]
    Ask,
    Overwrite,
    OverwriteIfNewer,
    OverwriteIfSizeDiffers,
    Resume,
    Rename,
    Skip,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct JobOptions {
    pub conflict: ConflictPolicy,
    pub verify: VerifyMode,
    /// Per-file connection ceiling; `None` = the engine default.
    pub max_connections: Option<usize>,
    /// Bytes per second for this job; 0 = unlimited.
    pub limit_bps: u64,
    /// Skip the recycle bin for local deletes (VFS-4).
    pub permanent_delete: bool,
    pub direct_write: bool,
    /// Do not stop for confirmations (CLI `--yes`).
    pub assume_yes: bool,
    /// Never ask: a question fails the item instead (CLI-3, no terminal).
    pub non_interactive: bool,
    pub preserve_mtime: bool,
}

impl Default for JobOptions {
    fn default() -> Self {
        Self {
            conflict: ConflictPolicy::Ask,
            verify: VerifyMode::Auto,
            max_connections: None,
            limit_bps: 0,
            permanent_delete: false,
            direct_write: false,
            assume_yes: false,
            non_interactive: false,
            preserve_mtime: true,
        }
    }
}

/// An HTTP(S) download source. Cookies and headers are needed to resume after
/// a restart, so they live in the journal; they are never logged (SEC-2).
#[derive(Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct UrlSource {
    pub url: String,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    #[serde(default)]
    pub cookies: Option<String>,
    #[serde(default)]
    pub referer: Option<String>,
    #[serde(default)]
    pub user_agent: Option<String>,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
    /// Name to save as; `None` = what the server suggests.
    #[serde(default)]
    pub file_name: Option<String>,
}

impl std::fmt::Debug for UrlSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UrlSource").field("url", &ls_backends::http::redact_url(&self.url)).finish_non_exhaustive()
    }
}

/// Where sources go.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Dest {
    /// Into this folder, keeping each source's name.
    Into(Location),
    /// One source to exactly this path (rename, save-as).
    Exact(Location),
}

/// One primitive action of a prepared batch (sync plans).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Action {
    Mkdir(Location),
    Copy {
        from: Location,
        to: Location,
        #[serde(default)]
        size: u64,
    },
    Move {
        from: Location,
        to: Location,
        #[serde(default)]
        size: u64,
    },
    Delete {
        at: Location,
        is_dir: bool,
    },
}

/// Why an item was left alone (SYNC-6).
pub const CHANGED_SINCE_PREVIEW: &str =
    "It changed after the preview, so it was left alone. Compare again to include it.";

/// What a preview saw of a file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Seen {
    pub size: u64,
    /// Not compared when the listing had no time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtime_ms: Option<i64>,
}

impl Seen {
    pub fn is(&self, e: &ls_vfs::Entry) -> bool {
        e.is_file() && e.size == self.size && self.mtime_ms.is_none_or(|t| e.mtime_ms == Some(t))
    }
}

/// What must still be true of a batch item when its turn comes (SYNC-6).
/// An item for which it is not is skipped. `None`: not looked at.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Expected {
    /// The file the action reads, moves or deletes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Seen>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<Target>,
}

/// What a preview saw where an action writes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Target {
    Absent,
    File(Seen),
}

impl Target {
    pub fn is(&self, e: Option<&ls_vfs::Entry>) -> bool {
        match (self, e) {
            (Target::Absent, None) => true,
            (Target::File(s), Some(e)) => s.is(e),
            _ => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobSpec {
    pub kind: JobKind,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub sources: Vec<Location>,
    #[serde(default)]
    pub dest: Option<Dest>,
    #[serde(default)]
    pub url: Option<UrlSource>,
    /// For `Batch`: `(phase, action)`; phases run in ascending order (SYNC-7).
    #[serde(default)]
    pub actions: Vec<(i32, Action)>,
    /// For `Batch`: one entry per action, or empty to check nothing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expected: Vec<Expected>,
    #[serde(default)]
    pub options: JobOptions,
}

impl JobSpec {
    pub fn copy(sources: Vec<Location>, dest: Dest) -> Self {
        Self {
            kind: JobKind::Copy,
            label: String::new(),
            sources,
            dest: Some(dest),
            url: None,
            actions: vec![],
            expected: vec![],
            options: Default::default(),
        }
    }
    pub fn mv(sources: Vec<Location>, dest: Dest) -> Self {
        Self { kind: JobKind::Move, ..Self::copy(sources, dest) }
    }
    pub fn delete(sources: Vec<Location>) -> Self {
        Self {
            kind: JobKind::Delete,
            label: String::new(),
            sources,
            dest: None,
            url: None,
            actions: vec![],
            expected: vec![],
            options: Default::default(),
        }
    }
    pub fn download(url: UrlSource, into: Location) -> Self {
        Self {
            kind: JobKind::Download,
            label: String::new(),
            sources: vec![],
            dest: Some(Dest::Into(into)),
            url: Some(url),
            actions: vec![],
            expected: vec![],
            options: Default::default(),
        }
    }
    pub fn batch(label: impl Into<String>, actions: Vec<(i32, Action)>) -> Self {
        Self {
            kind: JobKind::Batch,
            label: label.into(),
            sources: vec![],
            dest: None,
            url: None,
            actions,
            expected: vec![],
            options: Default::default(),
        }
    }
    pub fn with(mut self, f: impl FnOnce(&mut JobOptions)) -> Self {
        f(&mut self.options);
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum JobState {
    Queued,
    Scanning,
    Running,
    Paused,
    /// Waiting for the user (a question, or an interrupted rename — REN-4).
    NeedsAttention,
    Done,
    /// Finished, but some items failed.
    PartlyFailed,
    Failed,
    Cancelled,
}

impl JobState {
    pub fn is_finished(self) -> bool {
        matches!(self, JobState::Done | JobState::PartlyFailed | JobState::Failed | JobState::Cancelled)
    }
    pub fn as_str(self) -> &'static str {
        match self {
            JobState::Queued => "queued",
            JobState::Scanning => "scanning",
            JobState::Running => "running",
            JobState::Paused => "paused",
            JobState::NeedsAttention => "needs-attention",
            JobState::Done => "done",
            JobState::PartlyFailed => "partly-failed",
            JobState::Failed => "failed",
            JobState::Cancelled => "cancelled",
        }
    }
    pub fn parse(s: &str) -> Self {
        match s {
            "scanning" => JobState::Scanning,
            "running" => JobState::Running,
            "paused" => JobState::Paused,
            "needs-attention" => JobState::NeedsAttention,
            "done" => JobState::Done,
            "partly-failed" => JobState::PartlyFailed,
            "failed" => JobState::Failed,
            "cancelled" => JobState::Cancelled,
            _ => JobState::Queued,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ItemState {
    Queued,
    Running,
    Paused,
    Done,
    Failed,
    Skipped,
    Cancelled,
    /// XFER-8: waiting for a refreshed link.
    LinkExpired,
}

impl ItemState {
    pub fn as_str(self) -> &'static str {
        match self {
            ItemState::Queued => "queued",
            ItemState::Running => "running",
            ItemState::Paused => "paused",
            ItemState::Done => "done",
            ItemState::Failed => "failed",
            ItemState::Skipped => "skipped",
            ItemState::Cancelled => "cancelled",
            ItemState::LinkExpired => "link-expired",
        }
    }
    pub fn parse(s: &str) -> Self {
        match s {
            "running" => ItemState::Running,
            "paused" => ItemState::Paused,
            "done" => ItemState::Done,
            "failed" => ItemState::Failed,
            "skipped" => ItemState::Skipped,
            "cancelled" => ItemState::Cancelled,
            "link-expired" => ItemState::LinkExpired,
            _ => ItemState::Queued,
        }
    }
    pub fn is_finished(self) -> bool {
        matches!(self, ItemState::Done | ItemState::Failed | ItemState::Skipped | ItemState::Cancelled)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Op {
    Mkdir,
    Transfer,
    /// One native call (file or whole folder).
    NativeRename,
    /// One object of an emulated move (REN-2).
    MoveObject,
    Delete,
    Rmdir,
    /// Move to the recycle bin.
    Trash,
}

impl Op {
    pub fn as_str(self) -> &'static str {
        match self {
            Op::Mkdir => "mkdir",
            Op::Transfer => "transfer",
            Op::NativeRename => "native-rename",
            Op::MoveObject => "move-object",
            Op::Delete => "delete",
            Op::Rmdir => "rmdir",
            Op::Trash => "trash",
        }
    }
    pub fn parse(s: &str) -> Self {
        match s {
            "mkdir" => Op::Mkdir,
            "native-rename" => Op::NativeRename,
            "move-object" => Op::MoveObject,
            "delete" => Op::Delete,
            "rmdir" => Op::Rmdir,
            "trash" => Op::Trash,
            _ => Op::Transfer,
        }
    }
}

/// REN-2: per-object state of an emulated move.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[repr(u8)]
pub enum MoveStep {
    Planned = 0,
    Copied = 1,
    Verified = 2,
    SourceDeleted = 3,
    Done = 4,
}

impl MoveStep {
    pub fn from_u8(n: u8) -> Self {
        match n {
            1 => MoveStep::Copied,
            2 => MoveStep::Verified,
            3 => MoveStep::SourceDeleted,
            4 => MoveStep::Done,
            _ => MoveStep::Planned,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ItemOutcome {
    pub strategy: Option<Strategy>,
    pub why: String,
    pub verified: Option<VerifyLevel>,
    pub seconds: f64,
    pub connections_peak: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ItemView {
    pub id: ItemId,
    pub job_id: JobId,
    pub op: Op,
    pub phase: i32,
    pub src: Option<Location>,
    pub dst: Option<Location>,
    pub size: u64,
    pub state: ItemState,
    pub bytes_done: u64,
    pub error: Option<String>,
    pub outcome: Option<ItemOutcome>,
    pub move_step: Option<MoveStep>,
}

impl ItemView {
    /// The name shown in the queue.
    pub fn display_name(&self) -> String {
        self.dst.as_ref().or(self.src.as_ref()).map(|l| l.name().to_string()).unwrap_or_default()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobView {
    pub id: JobId,
    pub kind: JobKind,
    pub label: String,
    pub state: JobState,
    pub created_ms: i64,
    pub finished_ms: Option<i64>,
    pub error: Option<String>,
    pub total_items: u64,
    pub done_items: u64,
    pub failed_items: u64,
    pub skipped_items: u64,
    pub total_bytes: u64,
    pub done_bytes: u64,
    pub scan_done: bool,
    /// Set for emulated moves: how the move is carried out (REN-5).
    pub move_method: Option<MoveMethod>,
    /// Bytes per second right now (0 when idle). Not persisted.
    #[serde(default)]
    pub rate_bps: f64,
    pub spec: JobSpec,
    /// An interrupted move is being undone (REN-4). The job is `Running`
    /// meanwhile; it cannot be paused or resumed, only waited for.
    #[serde(default)]
    pub rolling_back: bool,
    /// At least one item waits for a fresh link (XFER-17).
    #[serde(default)]
    pub link_expired: bool,
    /// Place in the queue, counted from 1, while the job waits its turn.
    #[serde(default)]
    pub queue_position: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Choice {
    Overwrite,
    OverwriteIfNewer,
    OverwriteIfSizeDiffers,
    Skip,
    Rename,
    Resume,
    /// Proceed with a confirmed operation.
    Continue,
    Cancel,
    /// REN-8: lock prevents deleting the source — copy without deleting.
    CopyInstead,
    /// REN-4.
    ResumeMove,
    RollBack,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum QuestionKind {
    /// UI-9.
    Conflict { src: Box<Entry>, dst: Box<Entry>, dst_location: Location },
    /// REN-10: large or costly emulated operation.
    ConfirmEmulated { objects: u64, bytes: u64, method: MoveMethod, transfers_data: bool },
    /// REN-8.
    DeleteBlocked { path: Location },
    /// REN-4.
    InterruptedMove { done: u64, total: u64 },
    /// SYNC-8 style guard raised by a batch.
    Confirm { title: String, detail: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Question {
    pub id: u64,
    pub job_id: JobId,
    pub item_id: Option<ItemId>,
    pub kind: QuestionKind,
    pub choices: Vec<Choice>,
    /// Whether "apply to the rest of this job" makes sense (UI-9).
    pub can_apply_to_all: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answer {
    pub choice: Choice,
    pub apply_to_all: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Event {
    Job(Box<JobView>),
    Item(Box<ItemView>),
    /// Live progress of one transfer, at most ~10 per second each (ARCH-3).
    Progress {
        job_id: JobId,
        item_id: ItemId,
        progress: ls_xfer::Progress,
    },
    Question(Box<Question>),
    QuestionClosed {
        id: u64,
    },
    JobRemoved {
        id: JobId,
    },
    /// Settings changed on disk or over IPC (UI-22).
    SettingsChanged,
}
