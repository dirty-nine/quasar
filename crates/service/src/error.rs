//! The one error type every command returns.
//!
//! `code` is stable (the UI switches on it); `message` is plain English for
//! people and may change. The full list of codes is [`ERROR_CODES`].

use serde::{Deserialize, Serialize};

/// Another operation is running, or the command does not fit the current
/// phase (e.g. undo while a run is active, start twice).
pub const BUSY: &str = "busy";
/// A run was asked to start without a backup and without an explicit,
/// confirmed opt-out.
pub const NO_BACKUP: &str = "no_backup";
/// The backup zip could not be created or did not verify; nothing was
/// modified.
pub const BACKUP_FAILED: &str = "backup_failed";
/// The folder does not exist, is not a folder or cannot be read.
pub const BAD_FOLDER: &str = "bad_folder";
/// Undo is not possible: no finished run, the run had no backup, or the
/// backup zip / folder is no longer where it was.
pub const UNDO_UNAVAILABLE: &str = "undo_unavailable";
/// The restore itself refused to run (damaged zip, unsafe entry names, ...).
pub const RESTORE_FAILED: &str = "restore_failed";
/// The operation was cancelled by the user.
pub const CANCELLED: &str = "cancelled";
/// The run journal could not be written or resumed.
pub const JOURNAL: &str = "journal";
/// There is no interrupted run to resume for this folder.
pub const NOT_RESUMABLE: &str = "not_resumable";
/// A fresh run was asked for while the folder has an interrupted run that
/// can be resumed; pass `discard_resumable: true` to start over.
pub const RESUMABLE_EXISTS: &str = "resumable_exists";
/// A preset name is invalid, built in (cannot be deleted/overwritten) or
/// unknown.
pub const BAD_PRESET: &str = "bad_preset";
/// A file-system error.
pub const IO: &str = "io";
/// A bug or an unexpected failure (a sidecar tool, the index, ...).
pub const INTERNAL: &str = "internal";

/// Every code a command can return. Changing this list is a breaking change
/// for the UI (a snapshot test guards it).
pub const ERROR_CODES: &[&str] = &[
    BUSY,
    NO_BACKUP,
    BACKUP_FAILED,
    BAD_FOLDER,
    UNDO_UNAVAILABLE,
    RESTORE_FAILED,
    CANCELLED,
    JOURNAL,
    NOT_RESUMABLE,
    RESUMABLE_EXISTS,
    BAD_PRESET,
    IO,
    INTERNAL,
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceError {
    pub code: String,
    pub message: String,
}

impl ServiceError {
    pub fn new(code: &str, message: impl Into<String>) -> ServiceError {
        debug_assert!(ERROR_CODES.contains(&code), "unknown error code {code}");
        ServiceError { code: code.to_string(), message: message.into() }
    }

    pub fn busy(what: &str, phase: crate::Phase) -> ServiceError {
        ServiceError::new(BUSY, format!("Cannot {what} right now: {}.", phase.describe()))
    }

    /// Maps a core error; `ctx` names the step ("scan", "backup", ...).
    pub fn from_core(code_for_io: &str, e: squeeze_core::Error) -> ServiceError {
        use squeeze_core::Error as E;
        match e {
            E::Cancelled => ServiceError::new(CANCELLED, "Cancelled."),
            E::Backup(m) if m == squeeze_core::backup::CANCELLED => ServiceError::new(CANCELLED, "Backup cancelled; nothing was changed."),
            E::Backup(m) => ServiceError::new(BACKUP_FAILED, format!("The backup failed, so no file was changed: {m}")),
            E::Journal(m) => ServiceError::new(JOURNAL, m),
            E::Io(io) => ServiceError::new(code_for_io, io.to_string()),
            other => ServiceError::new(INTERNAL, other.to_string()),
        }
    }
}

impl std::fmt::Display for ServiceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for ServiceError {}

pub type ServiceResult<T> = std::result::Result<T, ServiceError>;
