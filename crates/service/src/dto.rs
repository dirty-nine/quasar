//! JSON-serialisable values exchanged with the UI.
//!
//! Every path sent to the UI goes through [`display_path`] (no `\\?\`
//! prefix); the service keeps the real (canonical, possibly extended-length)
//! paths internally.

use serde::{Deserialize, Serialize};
use squeeze_core::{FileKind, Outcome, SkipReason};
use std::path::Path;

/// A path as shown to people: the Windows extended-length prefix is removed
/// (`\\?\C:\x` → `C:\x`, `\\?\UNC\srv\share\x` → `\\srv\share\x`). Other
/// paths are returned unchanged (lossy for non-Unicode names).
pub fn display_path(p: &Path) -> String {
    display_str(&p.to_string_lossy())
}

/// [`display_path`] on a string.
pub fn display_str(s: &str) -> String {
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        s.to_string()
    }
}

/// Where the service is in its single-run state machine.
///
/// `Idle → Scanning/Estimating → BackingUp → Running ⇄ Paused → Finished →
/// Undoing`. Only one operation runs at a time; a command that does not fit
/// the phase returns the `busy` error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Idle,
    Scanning,
    Estimating,
    BackingUp,
    Running,
    Paused,
    Finished,
    Undoing,
}

impl Phase {
    /// True when no operation is in progress (a new one may start).
    pub fn is_quiet(self) -> bool {
        matches!(self, Phase::Idle | Phase::Finished)
    }

    pub(crate) fn describe(self) -> &'static str {
        match self {
            Phase::Idle | Phase::Finished => "nothing is running",
            Phase::Scanning => "a folder is being scanned",
            Phase::Estimating => "an estimate is running",
            Phase::BackingUp => "the backup is being written",
            Phase::Running => "a compression run is in progress",
            Phase::Paused => "a compression run is paused",
            Phase::Undoing => "originals are being restored",
        }
    }
}

// ------------------------------------------------------------------ scan

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Image,
    Video,
    Sidecar,
    Raw,
    Other,
}

impl From<FileKind> for Kind {
    fn from(k: FileKind) -> Kind {
        match k {
            FileKind::Image => Kind::Image,
            FileKind::Video => Kind::Video,
            FileKind::Sidecar => Kind::Sidecar,
            FileKind::Raw => Kind::Raw,
            FileKind::Other => Kind::Other,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KindTotal {
    pub kind: Kind,
    pub files: u64,
    pub bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirTotal {
    /// Display path of the directory.
    pub dir: String,
    /// The directory relative to the scanned folder ("" for the folder itself).
    pub relative: String,
    pub bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathMessage {
    pub path: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanReport {
    /// Display path of the (canonical) folder.
    pub folder: String,
    pub by_kind: Vec<KindTotal>,
    pub by_dir: Vec<DirTotal>,
    pub total_files: u64,
    pub total_bytes: u64,
    /// Entries that could not be read (they are left alone).
    pub unreadable: Vec<PathMessage>,
    /// Symbolic links and junctions that were not followed (path + reason).
    /// Cloud placeholders (OneDrive) are ordinary files and are scanned.
    pub skipped_links: Vec<PathMessage>,
    /// Live Photo pairs (a still and a video with the same name), kept intact.
    pub live_photo_pairs: u64,
    /// `.xmp` / `.aae` sidecar files (never modified).
    pub sidecars: u64,
    /// RAW files (untouched unless `include_raw`).
    pub raw: u64,
}

// ------------------------------------------------------------------ techniques / estimate

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TechniqueInfo {
    pub id: String,
    pub label: String,
    pub kinds: Vec<String>,
    pub why: String,
    pub why_not: String,
    pub risk: String,
    pub typical_savings: String,
    pub lossy: bool,
}

impl From<squeeze_core::compressor::TechniqueInfo> for TechniqueInfo {
    fn from(t: squeeze_core::compressor::TechniqueInfo) -> TechniqueInfo {
        TechniqueInfo {
            id: t.id.into(),
            label: t.label.into(),
            kinds: t.kinds.into_iter().map(String::from).collect(),
            why: t.why.into(),
            why_not: t.why_not.into(),
            risk: t.risk.into(),
            typical_savings: t.typical_savings.into(),
            lossy: t.lossy,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExtRange {
    pub ext: String,
    pub low: u64,
    pub high: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExtPercent {
    pub ext: String,
    pub percent: f32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Estimate {
    /// Conservative bytes saved.
    pub low: u64,
    /// Optimistic bytes saved.
    pub high: u64,
    pub by_ext: Vec<ExtRange>,
    pub notes: Vec<String>,
    /// Share of each extension's samples the quality check rejected.
    pub quality_skipped: Vec<ExtPercent>,
    /// Files the run would process and their total size.
    pub eligible_files: u64,
    pub eligible_bytes: u64,
}

// ------------------------------------------------------------------ run

/// How the originals are protected. There is no default: the UI must send
/// one. `OptOut { confirmed: false }` is refused with `no_backup`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum BackupChoice {
    Create,
    OptOut { confirmed: bool },
}

/// Returned by `start_run` / `resume_interrupted` once the backup is
/// verified and the job is running.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunStarted {
    pub folder: String,
    /// Files in the whole run (including ones done before a resume).
    pub total_files: u64,
    pub total_bytes: u64,
    /// Display path of the verified backup zip; `None` when opted out.
    pub backup_zip: Option<String>,
    pub resumed: bool,
    /// Files already done in earlier sessions of a resumed run.
    pub already_done: u64,
    /// The run has no backup (opted out when it was first started); the UI
    /// should say so, in particular when resuming.
    pub backup_opted_out: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileStatus {
    Replaced,
    Skipped,
    Failed,
}

/// Stable snake_case name of a skip reason.
pub fn skip_reason_code(r: SkipReason) -> &'static str {
    match r {
        SkipReason::NotSmaller => "not_smaller",
        SkipReason::QualityBelowThreshold => "quality_below_threshold",
        SkipReason::Unsupported => "unsupported",
        SkipReason::Corrupt => "corrupt",
        SkipReason::Locked => "locked",
        SkipReason::ReadOnly => "read_only",
        SkipReason::Cancelled => "cancelled",
        SkipReason::HasAuxiliaryImages => "has_auxiliary_images",
    }
}

/// Payload of the `file_done` event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileResult {
    pub path: String,
    pub status: FileStatus,
    /// Sizes when replaced.
    pub before: Option<u64>,
    pub after: Option<u64>,
    /// Skip reason code (see [`skip_reason_code`]) when skipped.
    pub reason: Option<String>,
    /// Failure text when failed.
    pub message: Option<String>,
}

impl FileResult {
    pub fn new(path: &Path, o: &Outcome) -> FileResult {
        let path = display_path(path);
        match o {
            Outcome::Replaced { before, after } => FileResult {
                path,
                status: FileStatus::Replaced,
                before: Some(*before),
                after: Some(*after),
                reason: None,
                message: None,
            },
            Outcome::Skipped(r) => FileResult {
                path,
                status: FileStatus::Skipped,
                before: None,
                after: None,
                reason: Some(skip_reason_code(*r).into()),
                message: None,
            },
            Outcome::Failed(m) => FileResult {
                path,
                status: FileStatus::Failed,
                before: None,
                after: None,
                reason: None,
                message: Some(m.clone()),
            },
        }
    }
}

/// Counts and byte totals of replaced / skipped / failed files.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTotals {
    pub replaced: u64,
    pub skipped: u64,
    pub failed: u64,
    /// Sum of the original sizes of the replaced files.
    pub bytes_before: u64,
    /// Sum of the new sizes of the replaced files.
    pub bytes_after: u64,
}

impl SessionTotals {
    pub fn saved(&self) -> u64 {
        self.bytes_before.saturating_sub(self.bytes_after)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedFile {
    pub path: String,
    pub reason: String,
}

/// Payload of `run_finished` (also kept for `get_state`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunSummary {
    pub folder: String,
    /// The whole run, including sessions before a resume (from the journal).
    pub total: SessionTotals,
    /// Only what this app session did.
    pub this_session: SessionTotals,
    /// `total.bytes_before - total.bytes_after`.
    pub saved_bytes: u64,
    /// Files of the whole run, by final result.
    pub skipped: Vec<SkippedFile>,
    pub failed: Vec<PathMessage>,
    /// Files in progress when the run stopped (untouched).
    pub cancelled: u64,
    /// Files without a result (cancelled ones plus never started); untouched.
    pub not_processed: Vec<String>,
    /// Files done in earlier sessions of a resumed run.
    pub already_done: u64,
    /// Why the run stopped early: `cancelled`, `disk_full`,
    /// `journal_failed` or `internal_error`; `None` when every file was
    /// processed.
    pub stopped_reason: Option<String>,
    /// People-facing explanation of `stopped_reason`.
    pub stopped_message: Option<String>,
    pub backup_zip: Option<String>,
    /// True when Undo / Restore originals is possible (the run had a
    /// verified backup).
    pub undo_available: bool,
    pub resumed: bool,
}

/// Result of `undo_run`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreReport {
    pub folder: String,
    pub zip: String,
    pub restored: u64,
    /// Files that could not be restored (each left as it was), with why.
    pub failures: Vec<PathMessage>,
}

/// An interrupted run that `resume_interrupted` can continue.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResumeInfo {
    pub folder: String,
    pub started_at: String,
    pub total_files: u64,
    pub done_files: u64,
    pub remaining_files: u64,
    /// Saved so far by the earlier sessions.
    pub saved_bytes: u64,
    /// Display path of the run's backup zip; `None` when it was opted out.
    pub backup_zip: Option<String>,
    pub backup_opted_out: bool,
    /// The settings the run was started with (a resume uses them).
    pub settings: squeeze_core::Settings,
}

/// A finished run of a folder whose originals can still be restored from
/// its verified backup zip (`find_undoable`), also after the app restarted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UndoInfo {
    pub folder: String,
    /// Display path of the backup zip.
    pub zip: String,
    /// The zip's file name.
    pub zip_name: String,
    /// When the run started (journal header).
    pub started_at: String,
    pub files_replaced: u64,
    pub saved_bytes: u64,
}

/// What `get_state` returns (for a UI that reloads mid-run).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateInfo {
    pub phase: Phase,
    /// Folder of the current or last operation.
    pub folder: Option<String>,
    pub last_run: Option<RunSummary>,
    pub undo_available: bool,
    /// Text for the undo confirmation dialog.
    pub undo_warning: String,
}

/// Payload of `estimate_progress` (samples) and `undo_progress` (bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Count {
    pub done: u64,
    pub total: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackupStage {
    /// Files are being copied into the zip (`done`/`total` are bytes).
    Writing,
    /// The finished zip is re-read and checksummed against every file.
    Verifying,
    /// Verified; the run starts.
    Verified,
}

/// Payload of `backup_progress`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupProgress {
    pub stage: BackupStage,
    pub done_bytes: u64,
    pub total_bytes: u64,
}

/// Payload of `progress`. `done` never decreases within a run; `done` and
/// `total` count the whole run (earlier sessions of a resume included).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Progress {
    pub done: u64,
    pub total: u64,
    pub saved_bytes: u64,
}

/// Payload of `run_state`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunState {
    pub phase: Phase,
}
