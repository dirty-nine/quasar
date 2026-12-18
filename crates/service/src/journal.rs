//! Read-only view of a scheduler journal (see `squeeze_core::scheduler`):
//! whole-run totals across resumed sessions, and whether the run can be
//! resumed.
//!
//! The journal is JSON lines: a `header` line, then `file`, `resume` and
//! `end` lines. A torn or unreadable line is ignored, as the scheduler does.

use crate::dto::SessionTotals;
use serde::Deserialize;
use squeeze_core::scheduler::BackupState;
use squeeze_core::{FileEntry, Outcome, SkipReason};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Line {
    Header {
        version: u32,
        started_at: String,
        backup: BackupState,
        files: Vec<FileEntry>,
    },
    Resume {},
    File {
        path: PathBuf,
        outcome: Outcome,
    },
    End {
        cancelled: u64,
        not_processed: u64,
    },
}

#[derive(Debug, Clone)]
pub(crate) struct JournalView {
    pub started_at: String,
    pub backup: BackupState,
    pub files: Vec<FileEntry>,
    /// Last recorded outcome per file.
    pub results: HashMap<PathBuf, Outcome>,
    /// The last session ended with every file processed (an `end` line with
    /// nothing cancelled or left over, after the last `resume`).
    pub complete: bool,
}

fn is_done(o: &Outcome) -> bool {
    match o {
        Outcome::Replaced { .. } => true,
        Outcome::Skipped(r) => *r != SkipReason::Cancelled,
        Outcome::Failed(_) => false,
    }
}

impl JournalView {
    pub fn read(path: &Path) -> Option<JournalView> {
        let bytes = std::fs::read(path).ok()?;
        let mut lines = bytes.split(|&b| b == b'\n');
        let Ok(Line::Header { version, started_at, backup, files }) = serde_json::from_slice::<Line>(lines.next()?) else {
            return None;
        };
        // Same rule as the scheduler: another version cannot be resumed.
        if version != squeeze_core::scheduler::JOURNAL_VERSION {
            return None;
        }
        let mut v = JournalView { started_at, backup, files, results: HashMap::new(), complete: false };
        for l in lines {
            match serde_json::from_slice::<Line>(l) {
                Ok(Line::File { path, outcome }) => {
                    v.complete = false;
                    v.results.insert(path, outcome);
                }
                Ok(Line::Resume {}) => v.complete = false,
                Ok(Line::End { cancelled, not_processed }) => v.complete = cancelled == 0 && not_processed == 0,
                _ => {}
            }
        }
        Some(v)
    }

    /// Files recorded as done (replaced or skipped for a reason other than
    /// a cancel); a resume does not process them again.
    pub fn done_count(&self) -> u64 {
        self.files.iter().filter(|f| self.results.get(&f.path).is_some_and(is_done)).count() as u64
    }

    pub fn remaining(&self) -> u64 {
        self.files.len() as u64 - self.done_count()
    }

    /// Interrupted (crash, cancel, disk full) with files left to do.
    pub fn resumable(&self) -> bool {
        !self.complete && self.remaining() > 0
    }

    /// Totals of the whole run, all sessions (last result per file).
    pub fn totals(&self) -> SessionTotals {
        let mut t = SessionTotals::default();
        for f in &self.files {
            match self.results.get(&f.path) {
                Some(Outcome::Replaced { before, after }) => {
                    t.replaced += 1;
                    t.bytes_before += before;
                    t.bytes_after += after;
                }
                Some(Outcome::Skipped(r)) if *r != SkipReason::Cancelled => t.skipped += 1,
                Some(Outcome::Failed(_)) => t.failed += 1,
                _ => {}
            }
        }
        t
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(version: u32) -> String {
        format!(
            "{{\"type\":\"header\",\"version\":{version},\"started_at\":\"x\",\"settings_hash\":\"h\",\"backup\":\"OptedOut\",\"files\":[]}}\n"
        )
    }

    #[test]
    fn only_the_current_journal_version_is_read() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("j.jsonl");
        std::fs::write(&p, header(squeeze_core::scheduler::JOURNAL_VERSION)).unwrap();
        assert!(JournalView::read(&p).is_some());
        std::fs::write(&p, header(squeeze_core::scheduler::JOURNAL_VERSION + 1)).unwrap();
        assert!(JournalView::read(&p).is_none());
    }
}
