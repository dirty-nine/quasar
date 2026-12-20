//! The command layer of Squeeze, free of Tauri so it is fully testable.
//!
//! [`Service`] owns the single-run state machine (see [`Phase`]) and turns
//! `squeeze_core` calls into JSON-friendly results ([`dto`]) and events
//! ([`ServiceEvent`]). The Tauri crate (`squeeze-app`) only wraps each method
//! in a `#[tauri::command]` and forwards events with `app.emit`.
//!
//! # Safety rules enforced here
//!
//! * A run starts only with [`BackupChoice::Create`] (zip created next to the
//!   folder and verified before any file changes) or an explicit
//!   `OptOut { confirmed: true }`.
//! * The job is started with exactly the list of files that was backed up,
//!   with canonical paths; `Job::start` verifies the zip against that list
//!   (`backup::verify_backup`, exact) before it touches anything, and refuses
//!   to start otherwise.
//! * One operation at a time: scan, estimate, backup, run and undo exclude
//!   each other; a command that does not fit the phase returns `busy`.
//!   Undo is never possible while anything runs, and only for a finished run
//!   that had a verified backup.
//! * Paths sent to the UI never carry the `\\?\` prefix ([`display_path`]).

pub mod dto;
pub mod error;
pub mod events;
mod journal;
mod preview;

pub use dto::*;
pub use error::{ServiceError, ServiceResult, ERROR_CODES};
pub use events::{ServiceEvent, Sink, EVENT_NAMES};
pub use preview::Comparison;

use error as code;
use events::{Emitter, Msg};
use journal::JournalView;
use sha2::{Digest, Sha256};
use squeeze_core::backup::{self, BackupHooks, BackupInfo};
use squeeze_core::cancel::{self, CancelToken};
use squeeze_core::compressor::Registry;
use squeeze_core::estimate;
use squeeze_core::presets;
use squeeze_core::scan;
use squeeze_core::scheduler::{self, BackupState, Job, JobControl, StopReason, Summary};
use squeeze_core::{adapters, FileEntry, FileKind, Mode, Settings};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

/// Text for the undo confirmation dialog.
pub const UNDO_WARNING: &str = "Undo puts every file from the backup zip back into the folder, with its \
original date and time. Any change you made to those files after the run (edits, rotations, retouching) \
will be overwritten by the backed-up original. Files added to the folder since then are left alone, and \
the backup zip itself stays where it is.";

/// Where the service keeps its files and finds the sidecar tools.
#[derive(Debug, Clone)]
pub struct ServiceConfig {
    /// App data: scan indexes (`index/`) and run journals (`journals/`).
    pub data_dir: PathBuf,
    /// App config: `last.json` and `presets/`.
    pub config_dir: PathBuf,
    /// Directory holding the bundled sidecar tools. When set and the
    /// `SQUEEZE_SIDECAR_DIR` environment variable is not, the variable is
    /// set to it, so `Tool::locate` searches it first (then `PATH`). An
    /// existing variable (a developer override) wins.
    pub sidecar_dir: Option<PathBuf>,
    /// Worker threads for a run; 0 = number of cores minus one (at least 1).
    pub workers: usize,
    /// Minimum spacing of coalesced progress events (default 100 ms).
    pub progress_interval: Duration,
    /// Images sampled by an estimate.
    pub estimate_samples: usize,
    /// Replaces the free-space query of the backup (tests); `None` = real.
    pub free_space: Option<fn(&Path) -> std::io::Result<u64>>,
    /// Fault injection for tests (feature `test-hooks`, off in the app).
    #[cfg(feature = "test-hooks")]
    pub hooks: TestHooks,
}

/// Fault-injection points (feature `test-hooks` only).
#[cfg(feature = "test-hooks")]
#[derive(Debug, Clone, Default)]
pub struct TestHooks {
    /// Called with the new zip right after it was written, before it is
    /// verified (tests tamper with it or panic).
    pub after_backup: Option<fn(&Path)>,
    /// Called with the journal path right before `Job::start` (a panic here
    /// simulates a crash while the backup is being verified).
    pub before_job_start: Option<fn(&Path)>,
    /// Called in the run thread before the job is joined (a panic here
    /// simulates a bug in the run thread).
    pub in_run_thread: Option<fn()>,
}

macro_rules! hook {
    ($self:expr, $name:ident $(, $arg:expr)?) => {
        #[cfg(feature = "test-hooks")]
        if let Some(h) = $self.0.cfg.hooks.$name {
            h($($arg)?);
        }
    };
}

impl ServiceConfig {
    pub fn new(data_dir: impl Into<PathBuf>, config_dir: impl Into<PathBuf>, sidecar_dir: Option<PathBuf>) -> Self {
        ServiceConfig {
            data_dir: data_dir.into(),
            config_dir: config_dir.into(),
            sidecar_dir,
            workers: 0,
            progress_interval: Duration::from_millis(100),
            estimate_samples: 30,
            free_space: None,
            #[cfg(feature = "test-hooks")]
            hooks: TestHooks::default(),
        }
    }
}

struct LastRun {
    folder: PathBuf,
    backup: BackupState,
    summary: RunSummary,
    /// Undo already restored this run's originals.
    undone: bool,
    /// The backup zip was deleted on purpose ("Delete safety copy").
    deleted: bool,
}

enum Active {
    None,
    /// Scanning or writing the backup of a run.
    Flag(Arc<AtomicBool>),
    Estimate(CancelToken),
    Job(JobControl, Arc<AtomicBool>),
}

struct State {
    phase: Phase,
    folder: Option<PathBuf>,
    active: Active,
    last: Option<LastRun>,
    /// Hand-picked files: their common folder and the picks. A run of that
    /// folder then touches nothing else.
    picked: Option<(PathBuf, Vec<PathBuf>)>,
}

struct Shared {
    cfg: ServiceConfig,
    reg: Arc<Registry>,
    em: Emitter,
    state: Mutex<State>,
}

/// The service. Cheap to clone; all clones share one state.
#[derive(Clone)]
pub struct Service(Arc<Shared>);

fn lock(m: &Mutex<State>) -> MutexGuard<'_, State> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn io_err(code_: &str, what: &str, p: &Path, e: impl std::fmt::Display) -> ServiceError {
    ServiceError::new(code_, format!("{what} {}: {e}", display_path(p)))
}

/// `<path>.prev`: where a fresh start keeps the earlier run until the new
/// one has really started.
fn prev_of(p: &Path) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(".prev");
    PathBuf::from(s)
}

fn exists(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok()
}

/// The earlier run's journal and settings, moved to `<path>.prev` while a
/// fresh run starts. Only what was actually moved is ever put back, and
/// nothing is deleted except the `.prev` copies once the new run started.
struct Aside {
    /// `(original path, .prev path)` of each file that was moved.
    moved: Vec<(PathBuf, PathBuf)>,
}

impl Aside {
    /// Moves the existing ones of `journal` and `settings` aside. On error
    /// whatever was moved is put back and the error returned.
    fn move_pair(journal: &Path, settings: &Path) -> std::io::Result<Aside> {
        let mut a = Aside { moved: Vec::new() };
        for p in [journal, settings] {
            if !exists(p) {
                continue;
            }
            let prev = prev_of(p);
            // A stale `.prev` (a run discarded earlier, whose replacement
            // started) may go; anything else in the way stops the start.
            let r = remove_if_exists(&prev).and_then(|_| fs::rename(p, &prev));
            if let Err(e) = r {
                let _ = a.put_back();
                return Err(e);
            }
            a.moved.push((p.to_path_buf(), prev));
        }
        Ok(a)
    }

    /// Renames every moved file back. The original paths must be free.
    fn put_back(&self) -> std::io::Result<()> {
        let mut first_err = None;
        for (p, prev) in self.moved.iter().rev() {
            if let Err(e) = fs::rename(prev, p) {
                first_err.get_or_insert(e);
            }
        }
        first_err.map_or(Ok(()), Err)
    }

    /// The new run started: the earlier run is gone for good.
    fn discard(self) {
        for (_, prev) in self.moved {
            let _ = fs::remove_file(prev);
        }
    }
}

fn read_settings(p: &Path) -> Option<Settings> {
    fs::read(p).ok().and_then(|b| serde_json::from_slice(&b).ok())
}

fn remove_if_exists(p: &Path) -> std::io::Result<()> {
    match fs::remove_file(p) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Runs `f`, turning a panic into an `internal` error.
fn guarded<T>(what: &str, f: impl FnOnce() -> ServiceResult<T>) -> ServiceResult<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
        .unwrap_or_else(|_| Err(ServiceError::new(code::INTERNAL, format!("internal error while trying to {what}"))))
}

/// Stable key of a folder: hex SHA-256 (first 16 bytes) of its canonical path.
fn folder_key(canon: &Path) -> String {
    Sha256::digest(canon.as_os_str().as_encoded_bytes()).iter().take(16).map(|b| format!("{b:02x}")).collect()
}

/// The folder as an existing, canonical directory.
fn canonical_folder(path: &str) -> ServiceResult<PathBuf> {
    if path.trim().is_empty() {
        return Err(ServiceError::new(code::BAD_FOLDER, "No folder was chosen."));
    }
    let p = Path::new(path);
    let canon = fs::canonicalize(p).map_err(|e| io_err(code::BAD_FOLDER, "Cannot open the folder", p, e))?;
    if !canon.is_dir() {
        return Err(ServiceError::new(code::BAD_FOLDER, format!("{} is not a folder.", display_path(&canon))));
    }
    Ok(canon)
}

/// Files a run (and an estimate) would process, mirroring the pipeline's
/// kind gate and the registry's routing.
fn eligible(entries: Vec<FileEntry>, reg: &Registry, s: &Settings) -> Vec<FileEntry> {
    entries
        .into_iter()
        .filter(|f| {
            let wanted = match f.kind {
                FileKind::Image => s.images,
                // A camera video re-encoded losslessly is always bigger: in
                // that mode videos are not encoded, nor copied into the backup.
                FileKind::Video => s.videos && !matches!(s.mode, Mode::Lossless),
                FileKind::Raw => s.include_raw,
                FileKind::Sidecar | FileKind::Other => false,
            };
            wanted && f.size > 0 && f.path.extension().is_some_and(|e| reg.for_file(&e.to_string_lossy(), s).is_some())
        })
        .collect()
}

fn stop_text(r: &StopReason) -> (String, String) {
    match r {
        StopReason::Cancelled => (
            "cancelled".into(),
            "You cancelled the run. Files that were not processed are untouched; you can resume the run later \
             or undo what was done."
                .into(),
        ),
        StopReason::DiskFull => (
            "disk_full".into(),
            "The disk is full, so the run stopped. Every file that was not replaced is untouched. Free some \
             space, then resume the run."
                .into(),
        ),
        StopReason::JournalFailed(m) => (
            "journal_failed".into(),
            format!(
                "The run stopped because its progress log could not be written ({m}). Files that were not \
                 processed are untouched."
            ),
        ),
    }
}

/// The summary shown to the UI: whole-run totals from the journal (so a
/// resumed run includes earlier sessions), plus this session's.
/// `earlier_done` counts files done before this session that were not
/// passed to the job (a resume passes only the remaining files).
fn summarize(folder: &Path, s: &Summary, view: Option<&JournalView>, resumed: bool, earlier_done: u64) -> RunSummary {
    let this_session = SessionTotals {
        replaced: s.replaced,
        skipped: s.skipped.len() as u64,
        failed: s.failed.len() as u64,
        bytes_before: s.bytes_before,
        bytes_after: s.bytes_after,
    };
    let (total, skipped, failed) = match view {
        Some(v) => {
            let mut skipped = Vec::new();
            let mut failed = Vec::new();
            for f in &v.files {
                match v.results.get(&f.path) {
                    Some(squeeze_core::Outcome::Skipped(r)) if *r != squeeze_core::SkipReason::Cancelled => {
                        skipped.push(SkippedFile { path: display_path(&f.path), reason: skip_reason_code(*r).into() })
                    }
                    Some(squeeze_core::Outcome::Failed(m)) => {
                        failed.push(PathMessage { path: display_path(&f.path), message: m.clone() })
                    }
                    _ => {}
                }
            }
            (v.totals(), skipped, failed)
        }
        None => (
            this_session.clone(),
            s.skipped
                .iter()
                .map(|(p, r)| SkippedFile { path: display_path(p), reason: skip_reason_code(*r).into() })
                .collect(),
            s.failed.iter().map(|(p, m)| PathMessage { path: display_path(p), message: m.clone() }).collect(),
        ),
    };
    let (stopped_reason, stopped_message) = match &s.stopped_reason {
        Some(r) => {
            let (c, m) = stop_text(r);
            (Some(c), Some(m))
        }
        None => (None, None),
    };
    RunSummary {
        folder: display_path(folder),
        saved_bytes: total.saved(),
        total,
        this_session,
        skipped,
        failed,
        cancelled: s.cancelled,
        not_processed: s.not_processed.iter().map(|p| display_path(p)).collect(),
        already_done: earlier_done + s.already_done.len() as u64,
        stopped_reason,
        stopped_message,
        backup_zip: s.backup.zip().map(display_path),
        undo_available: matches!(s.backup, BackupState::Verified(_)),
        resumed,
    }
}

/// The summary when the run thread itself failed (a bug): whole-run totals
/// from the journal when it can be read, and `internal_error` as the reason.
fn internal_error_summary(folder: &Path, journal: &Path, backup: &BackupState, resumed: bool, earlier_done: u64) -> RunSummary {
    let total = JournalView::read(journal).map(|v| v.totals()).unwrap_or_default();
    RunSummary {
        folder: display_path(folder),
        saved_bytes: total.saved(),
        total,
        this_session: SessionTotals::default(),
        skipped: Vec::new(),
        failed: Vec::new(),
        cancelled: 0,
        not_processed: Vec::new(),
        already_done: earlier_done,
        stopped_reason: Some("internal_error".into()),
        stopped_message: Some(
            "The run stopped because of an internal error. Files that were not processed are untouched; you can \
             resume the run or undo what was done."
                .into(),
        ),
        backup_zip: backup.zip().map(display_path),
        undo_available: matches!(backup, BackupState::Verified(_)),
        resumed,
    }
}

fn map_preset_err(e: squeeze_core::Error) -> ServiceError {
    match e {
        squeeze_core::Error::Io(io) if io.kind() == std::io::ErrorKind::InvalidInput => {
            ServiceError::new(code::BAD_PRESET, io.to_string())
        }
        squeeze_core::Error::Io(io) => ServiceError::new(code::IO, io.to_string()),
        other => ServiceError::new(code::INTERNAL, other.to_string()),
    }
}

/// What a run needs to start (fresh or resumed).
struct Launch {
    canon: PathBuf,
    files: Vec<FileEntry>,
    settings: Settings,
    journal: PathBuf,
    /// Fresh run: where to store its settings (for a later resume). An
    /// earlier journal of the folder is replaced only once the backup is
    /// done, so a failed start keeps an interrupted run resumable.
    settings_file: Option<PathBuf>,
    backup: BackupState,
    flag: Arc<AtomicBool>,
    resumed: bool,
    already_done: u64,
    total_files: u64,
    total_bytes: u64,
}

impl Service {
    /// A service with every bundled compressor registered.
    pub fn new(cfg: ServiceConfig, sink: Sink) -> Service {
        let mut reg = Registry::default();
        adapters::register_all(&mut reg);
        Service::with_registry(cfg, Arc::new(reg), sink)
    }

    /// A service with a given registry (tests inject scripted compressors).
    pub fn with_registry(cfg: ServiceConfig, reg: Arc<Registry>, sink: Sink) -> Service {
        if let Some(dir) = &cfg.sidecar_dir {
            if std::env::var_os(squeeze_core::tool::SIDECAR_DIR_ENV).is_none() {
                std::env::set_var(squeeze_core::tool::SIDECAR_DIR_ENV, dir);
            }
        }
        // Plain-path work folder for the C tools on Windows (see
        // squeeze_core::tool_paths): the app's data folder first, so photos
        // copied there stay in the user's own profile when it is ASCII.
        let mut roots = vec![cfg.data_dir.join("work")];
        roots.extend(squeeze_core::tool_paths::default_candidates());
        squeeze_core::tool_paths::init_work_root(&roots);
        let em = Emitter::spawn(sink, cfg.progress_interval);
        Service(Arc::new(Shared {
            cfg,
            reg,
            em,
            state: Mutex::new(State { phase: Phase::Idle, folder: None, active: Active::None, last: None, picked: None }),
        }))
    }

    fn em(&self) -> &Emitter {
        &self.0.em
    }

    fn journal_paths(&self, canon: &Path) -> ServiceResult<(PathBuf, PathBuf)> {
        let dir = self.0.cfg.data_dir.join("journals");
        fs::create_dir_all(&dir).map_err(|e| io_err(code::IO, "Cannot create", &dir, e))?;
        let key = folder_key(canon);
        let (journal, settings) = (dir.join(format!("{key}.jsonl")), dir.join(format!("{key}.settings.json")));
        // A crash while a fresh start had the earlier run moved aside (the
        // new run had not started: it has no journal yet). Put the earlier
        // run back as a pair: settings first, journal last, so a failed or
        // interrupted recovery is simply done again next time.
        let (jp, sp) = (prev_of(&journal), prev_of(&settings));
        if !exists(&journal) && exists(&jp) {
            let fail = |what: &str, p: &Path, e: std::io::Error| {
                io_err(code::JOURNAL, &format!("Cannot restore the interrupted run's {what}:"), p, e)
            };
            if exists(&sp) {
                fs::rename(&sp, &settings).map_err(|e| fail("settings", &settings, e))?;
            }
            fs::rename(&jp, &journal).map_err(|e| fail("progress log", &journal, e))?;
        }
        Ok((journal, settings))
    }

    /// The folder's interrupted run, if it can be resumed (journal readable,
    /// not complete, files left, settings saved).
    fn resumable_run(&self, canon: &Path) -> ServiceResult<Option<JournalView>> {
        let (journal, settings_file) = self.journal_paths(canon)?;
        Ok(JournalView::read(&journal).filter(|v| v.resumable() && settings_file.is_file()))
    }

    fn set_phase(&self, st: &mut State, phase: Phase) {
        if st.phase != phase {
            st.phase = phase;
            self.em().boundary(ServiceEvent::RunState(RunState { phase }));
        }
    }

    /// Enters `to` from a quiet phase; returns the phase to go back to.
    fn begin(&self, what: &str, to: Phase, active: Active) -> ServiceResult<Phase> {
        let mut st = lock(&self.0.state);
        if !st.phase.is_quiet() {
            return Err(ServiceError::busy(what, st.phase));
        }
        let prev = st.phase;
        st.active = active;
        self.set_phase(&mut st, to);
        Ok(prev)
    }

    fn end(&self, back: Phase) {
        let mut st = lock(&self.0.state);
        st.active = Active::None;
        self.set_phase(&mut st, back);
    }

    /// Runs `f` as a quiet-phase operation in `phase`, returning afterwards.
    fn op<T>(&self, what: &str, phase: Phase, active: Active, f: impl FnOnce() -> ServiceResult<T>) -> ServiceResult<T> {
        let back = self.begin(what, phase, active)?;
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        self.end(back);
        match r {
            Ok(r) => r,
            Err(_) => Err(ServiceError::new(code::INTERNAL, format!("internal error while trying to {what}"))),
        }
    }

    /// Waits until every event queued so far has reached the sink.
    pub fn flush_events(&self) {
        self.em().sync()
    }

    // ------------------------------------------------------------- queries

    /// The long step running right now ("Shrinking a video", 34), if any.
    pub fn activity(&self) -> Option<(&'static str, Option<u8>)> {
        squeeze_core::activity::current()
    }

    pub fn get_state(&self) -> StateInfo {
        let st = lock(&self.0.state);
        StateInfo {
            phase: st.phase,
            folder: st.folder.as_deref().map(display_path),
            last_run: st.last.as_ref().map(|l| l.summary.clone()),
            undo_available: st.phase.is_quiet()
                && st.last.as_ref().is_some_and(|l| !l.undone && !l.deleted && matches!(l.backup, BackupState::Verified(_))),
            undo_warning: UNDO_WARNING.into(),
        }
    }

    pub fn list_techniques(&self) -> Vec<TechniqueInfo> {
        self.0.reg.all_techniques().into_iter().map(TechniqueInfo::from).collect()
    }

    pub fn get_settings(&self) -> Settings {
        presets::load_last(&self.0.cfg.config_dir)
    }

    pub fn save_settings(&self, s: &Settings) -> ServiceResult<()> {
        fs::create_dir_all(&self.0.cfg.config_dir)
            .map_err(|e| io_err(code::IO, "Cannot create", &self.0.cfg.config_dir, e))?;
        presets::save_last(&self.0.cfg.config_dir, s).map_err(map_preset_err)
    }

    pub fn list_presets(&self) -> Vec<String> {
        presets::list_presets(&self.0.cfg.config_dir)
    }

    pub fn save_preset(&self, name: &str, s: &Settings) -> ServiceResult<()> {
        presets::save_preset(&self.0.cfg.config_dir, name, s).map_err(map_preset_err)
    }

    pub fn load_preset(&self, name: &str) -> ServiceResult<Settings> {
        presets::load_preset(&self.0.cfg.config_dir, name).map_err(map_preset_err)
    }

    pub fn delete_preset(&self, name: &str) -> ServiceResult<()> {
        presets::delete_preset(&self.0.cfg.config_dir, name).map_err(map_preset_err)
    }

    // ------------------------------------------------------------- scan

    /// Chooses what to compress: nothing or one folder clears the picks and
    /// works on whole folders again. Anything else is remembered, and the
    /// folder holding all of it is returned to stand for the selection.
    pub fn select(&self, paths: &[String]) -> ServiceResult<Option<String>> {
        let mut st = lock(&self.0.state);
        if !st.phase.is_quiet() {
            return Err(ServiceError::busy("choose files", st.phase));
        }
        st.picked = None;
        if paths.is_empty() {
            return Ok(None);
        }
        let items: Vec<PathBuf> = paths.iter().filter_map(|p| fs::canonicalize(p).ok()).collect();
        let bad = |m: &str| ServiceError::new(code::BAD_FOLDER, m);
        let mut root = items.first().and_then(|p| p.parent()).ok_or_else(|| bad("Those files can't be opened."))?.to_path_buf();
        if let [one] = items.as_slice() {
            if one.is_dir() {
                return Ok(Some(display_path(one)));
            }
        }
        for p in &items {
            while !p.starts_with(&root) {
                root = root.parent().ok_or_else(|| bad("Choose files from one drive at a time."))?.to_path_buf();
            }
        }
        let shown = display_path(&root);
        st.picked = Some((root, items));
        Ok(Some(shown))
    }

    fn picks(&self, canon: &Path) -> Option<Vec<PathBuf>> {
        lock(&self.0.state).picked.as_ref().filter(|(root, _)| root == canon).map(|(_, items)| items.clone())
    }

    /// Whether subfolders must be walked: picks decide this themselves.
    fn deep(&self, canon: &Path, recursive: bool) -> bool {
        match self.picks(canon) {
            Some(items) => items.iter().any(|p| p.is_dir() || p.parent() != Some(canon)),
            None => recursive,
        }
    }

    /// Drops everything that was not picked.
    fn narrow(&self, canon: &Path, entries: &mut Vec<FileEntry>) {
        if let Some(items) = self.picks(canon) {
            entries.retain(|e| items.iter().any(|p| e.path.starts_with(p)));
        }
    }

    /// Scans the folder, stores it in the folder's index and reports totals.
    pub fn scan_folder(&self, path: &str, recursive: bool) -> ServiceResult<ScanReport> {
        // Read-only and outside the state machine, so picking another folder
        // while a big one is still being looked through never says "busy".
        {
            let st = lock(&self.0.state);
            if !st.phase.is_quiet() {
                return Err(ServiceError::busy("scan a folder", st.phase));
            }
        }
        guarded("scan a folder", || {
            let canon = canonical_folder(path)?;
            let mut rep = scan::scan_quick(&canon, self.deep(&canon, recursive))
                .map_err(|e| io_err(code::BAD_FOLDER, "Cannot scan", &canon, e))?;
            self.narrow(&canon, &mut rep.entries);
            {
                let mut st = lock(&self.0.state);
                if st.phase.is_quiet() {
                    st.folder = Some(canon.clone());
                }
            }
            let mut kinds: Vec<(FileKind, u64, u64)> = Vec::new();
            let mut dirs: std::collections::BTreeMap<&Path, u64> = Default::default();
            for e in &rep.entries {
                match kinds.iter_mut().find(|k| k.0 == e.kind) {
                    Some(k) => {
                        k.1 += 1;
                        k.2 += e.size;
                    }
                    None => kinds.push((e.kind, 1, e.size)),
                }
                *dirs.entry(e.path.parent().unwrap_or(&canon)).or_default() += e.size;
            }
            let by_kind: Vec<KindTotal> =
                kinds.into_iter().map(|(k, files, bytes)| KindTotal { kind: k.into(), files, bytes }).collect();
            let by_dir = dirs
                .into_iter()
                .map(|(d, bytes)| DirTotal {
                    relative: d.strip_prefix(&canon).map(|r| r.to_string_lossy().into_owned()).unwrap_or_default(),
                    dir: display_path(d),
                    bytes,
                })
                .collect();
            let mut groups: HashMap<u64, (bool, bool)> = HashMap::new();
            for e in &rep.entries {
                if let Some(g) = e.group {
                    let s = groups.entry(g).or_default();
                    s.0 |= e.kind == FileKind::Image;
                    s.1 |= e.kind == FileKind::Video;
                }
            }
            let count = |k: FileKind| rep.entries.iter().filter(|e| e.kind == k).count() as u64;
            Ok(ScanReport {
                folder: display_path(&canon),
                by_kind,
                by_dir,
                total_files: rep.entries.len() as u64,
                total_bytes: rep.entries.iter().map(|e| e.size).sum(),
                unreadable: rep
                    .unreadable
                    .iter()
                    .map(|(p, m)| PathMessage { path: display_path(p), message: m.clone() })
                    .collect(),
                skipped_links: rep
                    .skipped_links
                    .iter()
                    .map(|(p, m)| PathMessage { path: display_path(p), message: m.clone() })
                    .collect(),
                live_photo_pairs: groups.values().filter(|(i, v)| *i && *v).count() as u64,
                sidecars: count(FileKind::Sidecar),
                raw: count(FileKind::Raw),
            })
        })
    }

    // ------------------------------------------------------------- estimate

    /// Sample-based estimate; cancellable with [`Service::cancel_run`];
    /// emits `estimate_progress`.
    pub fn run_estimate(&self, path: &str, s: &Settings) -> ServiceResult<Estimate> {
        let token = CancelToken::new();
        self.op("estimate", Phase::Estimating, Active::Estimate(token.clone()), || {
            self.em().send(Msg::Reset { base: Progress { done: 0, total: 0, saved_bytes: 0 } });
            let canon = canonical_folder(path)?;
            lock(&self.0.state).folder = Some(canon.clone());
            let mut entries = scan::scan(&canon, self.deep(&canon, s.recursive)).map_err(|e| io_err(code::BAD_FOLDER, "Cannot scan", &canon, e))?;
            self.narrow(&canon, &mut entries);
            let files = eligible(entries, &self.0.reg, s);
            let tx = self.em().sender();
            let progress = move |done: u64, total: u64| {
                let _ = tx.send(Msg::Estimate(Count { done, total }));
            };
            let seed = u64::from_le_bytes(Sha256::digest(folder_key(&canon)).as_slice()[..8].try_into().unwrap());
            let r = cancel::with_token(&token, || {
                estimate::estimate_in(&files, &self.0.reg, s, self.0.cfg.estimate_samples, seed, None, None, &progress)
            });
            if token.is_cancelled() {
                return Err(ServiceError::new(code::CANCELLED, "Estimate cancelled."));
            }
            let e = r.map_err(|e| ServiceError::from_core(code::IO, e))?;
            self.em().sync();
            Ok(Estimate {
                low: e.low,
                high: e.high,
                by_ext: e.by_ext.into_iter().map(|(ext, low, high)| ExtRange { ext, low, high }).collect(),
                notes: e.notes,
                quality_skipped: e.quality_skipped.into_iter().map(|(ext, percent)| ExtPercent { ext, percent }).collect(),
                eligible_files: files.len() as u64,
                eligible_bytes: files.iter().map(|f| f.size).sum(),
            })
        })
    }

    // ------------------------------------------------------------- run

    /// Scans the folder, creates and verifies the backup (unless opted out
    /// with confirmation), then starts the job on exactly the backed-up
    /// files. Returns once the job runs; `run_finished` follows.
    ///
    /// When the folder has an interrupted run that can be resumed, a fresh
    /// start is refused with `resumable_exists` unless `discard_resumable`
    /// is true. The earlier run's journal is only dropped once the new job
    /// has started; on any failure it is put back, still resumable.
    pub fn start_run(
        &self,
        path: &str,
        s: &Settings,
        choice: BackupChoice,
        discard_resumable: bool,
    ) -> ServiceResult<RunStarted> {
        if choice == (BackupChoice::OptOut { confirmed: false }) {
            return Err(ServiceError::new(
                code::NO_BACKUP,
                "A run without a backup must be confirmed: without the backup zip, Undo / Restore originals \
                 is not possible. Keep the backup on, or confirm that you want to run without one.",
            ));
        }
        let flag = Arc::new(AtomicBool::new(false));
        let back = self.begin("start a run", Phase::Scanning, Active::Flag(flag.clone()))?;
        let r = guarded("start a run", || {
            let l = self.prepare_fresh(path, s, choice, discard_resumable, flag)?;
            // A zip this call wrote, removed again when the start is
            // cancelled before any file changed (nothing to restore from it).
            let new_zip = l.backup.zip().map(Path::to_path_buf);
            let r = self.launch(l);
            if let (Err(e), Some(zip)) = (&r, new_zip) {
                if e.code == code::CANCELLED {
                    let _ = fs::remove_file(zip);
                }
            }
            r
        });
        if r.is_err() {
            self.end(back);
        }
        r
    }

    fn check_flag(flag: &AtomicBool) -> ServiceResult<()> {
        if flag.load(Ordering::SeqCst) {
            Err(ServiceError::new(code::CANCELLED, "Cancelled before any file was changed."))
        } else {
            Ok(())
        }
    }

    fn prepare_fresh(
        &self,
        path: &str,
        s: &Settings,
        choice: BackupChoice,
        discard_resumable: bool,
        flag: Arc<AtomicBool>,
    ) -> ServiceResult<Launch> {
        self.em().send(Msg::Reset { base: Progress { done: 0, total: 0, saved_bytes: 0 } });
        let canon = canonical_folder(path)?;
        lock(&self.0.state).folder = Some(canon.clone());
        if !discard_resumable {
            if let Some(v) = self.resumable_run(&canon)? {
                let backup = match v.backup.zip() {
                    Some(z) => format!("Its originals are in {}.", display_path(z)),
                    None => "It was started without a backup.".to_string(),
                };
                return Err(ServiceError::new(
                    code::RESUMABLE_EXISTS,
                    format!(
                        "This folder has an interrupted run ({} of {} files done). Resume it, or start over \
                         (the interrupted run is then forgotten; files it already compressed stay compressed). {backup}",
                        v.done_count(),
                        v.files.len()
                    ),
                ));
            }
        }
        let mut entries = scan::scan_cancellable(&canon, self.deep(&canon, s.recursive), &flag)
            .map_err(|e| ServiceError::from_core(code::BAD_FOLDER, e))?
            .entries;
        self.narrow(&canon, &mut entries);
        let files = eligible(entries, &self.0.reg, s);
        if files.is_empty() {
            return Err(ServiceError::new(
                code::BAD_FOLDER,
                "There is nothing to compress in this folder with the current settings.",
            ));
        }
        Self::check_flag(&flag)?;
        let (journal, settings_file) = self.journal_paths(&canon)?;
        let total_bytes = files.iter().map(|f| f.size).sum();

        let backup = match choice {
            BackupChoice::OptOut { .. } => BackupState::OptedOut,
            BackupChoice::Create => {
                {
                    let mut st = lock(&self.0.state);
                    Self::check_flag(&flag)?;
                    self.set_phase(&mut st, Phase::BackingUp);
                }
                let tx = self.em().sender();
                let progress = move |done: u64, total: u64| {
                    let _ = tx.send(Msg::Backup(BackupProgress { stage: BackupStage::Writing, done_bytes: done, total_bytes: total }));
                };
                let free_space = self.0.cfg.free_space.unwrap_or(backup::available_space);
                let hooks = BackupHooks { free_space: &free_space, cancel: Some(&flag) };
                let info = backup::create_backup_with(&canon, &files, progress, &hooks)
                    .map_err(|e| ServiceError::from_core(code::BACKUP_FAILED, e))?;
                hook!(self, after_backup, &info.zip);
                BackupState::Verified(info)
            }
        };
        Ok(Launch {
            canon,
            total_files: files.len() as u64,
            files,
            settings: s.clone(),
            journal,
            settings_file: Some(settings_file),
            backup,
            flag,
            resumed: false,
            already_done: 0,
            total_bytes,
        })
    }

    /// Starts the job (which verifies the backup first) and the thread that
    /// waits for it and reports `run_finished`.
    fn launch(&self, l: Launch) -> ServiceResult<RunStarted> {
        let em = self.em();
        Self::check_flag(&l.flag)?;
        if let BackupState::Verified(_) = &l.backup {
            em.send(Msg::Backup(BackupProgress { stage: BackupStage::Verifying, done_bytes: 0, total_bytes: l.total_bytes }));
        }
        let workers = match self.0.cfg.workers {
            0 => std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2),
            n => n,
        };
        preview::stop_thumbnails();
        // A fresh run replaces the folder's earlier (finished or interrupted)
        // run. Its journal and settings are moved aside as a pair (Job::start
        // would otherwise resume it) and dropped only once the new job has
        // started; the new settings are written only then, so a crash never
        // pairs the old journal with new settings (recovery: journal_paths).
        let aside = match &l.settings_file {
            Some(sf) => match Aside::move_pair(&l.journal, sf) {
                Ok(a) => Some(a),
                Err(e) => return Err(io_err(code::JOURNAL, "Cannot set the earlier run aside in", &l.journal, e)),
            },
            None => None,
        };
        // Spawn the run thread before the job exists: if that fails, nothing
        // has started (no job is left running behind a reset phase).
        let (job_tx, job_rx) = std::sync::mpsc::channel::<Job>();
        let me = self.clone();
        let canon = l.canon.clone();
        let journal = l.journal.clone();
        let backup_state = l.backup.clone();
        let resumed = l.resumed;
        let earlier_done = l.already_done;
        let spawned = std::thread::Builder::new().name("squeeze-run".into()).spawn(move || {
            let Ok(job) = job_rx.recv() else { return };
            let dto = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                hook!(me, in_run_thread);
                let summary = job.join();
                let view = JournalView::read(&journal);
                summarize(&canon, &summary, view.as_ref(), resumed, earlier_done)
            }))
            .unwrap_or_else(|_| internal_error_summary(&canon, &journal, &backup_state, resumed, earlier_done));
            let mut st = lock(&me.0.state);
            st.active = Active::None;
            st.last = Some(LastRun { folder: canon, backup: backup_state, summary: dto.clone(), undone: false, deleted: false });
            me.set_phase(&mut st, Phase::Finished);
            me.em().boundary(ServiceEvent::RunFinished(dto));
        });
        if let Err(e) = spawned {
            if let Some(a) = aside {
                let _ = a.put_back();
            }
            return Err(ServiceError::new(code::INTERNAL, format!("could not start the run thread: {e}")));
        }
        hook!(self, before_job_start, &l.journal);
        em.send(Msg::HoldJob);
        let tx = em.sender();
        let started = Job::start(
            l.files,
            self.0.reg.clone(),
            l.settings.clone(),
            l.journal.clone(),
            workers,
            l.backup.clone(),
            move |e| {
                let _ = tx.send(Msg::Job(e));
            },
        );
        let job = match started {
            Ok(j) => j,
            Err(e) => {
                em.send(Msg::ReleaseJob);
                if let Some(a) = aside {
                    // A journal at this path now can only be this call's.
                    let _ = remove_if_exists(&l.journal);
                    if let Err(pe) = a.put_back() {
                        return Err(io_err(
                            code::JOURNAL,
                            "The new run did not start, and the earlier run could not be put back in",
                            &l.journal,
                            pe,
                        ));
                    }
                }
                return Err(match e {
                    squeeze_core::Error::Backup(m) => ServiceError::new(
                        code::BACKUP_FAILED,
                        match l.backup.zip() {
                            Some(z) if !l.resumed => format!(
                                "The backup did not verify, so no file was changed: {m}. The unverified zip {} was \
                                 kept; you may delete it.",
                                display_path(z)
                            ),
                            _ => format!("The backup did not verify, so no file was changed: {m}"),
                        },
                    ),
                    e => ServiceError::from_core(code::IO, e),
                });
            }
        };
        if let Some(sf) = &l.settings_file {
            // The new run's settings (for a later resume). A failure only
            // makes this run not resumable; the run itself goes on.
            if let Ok(json) = serde_json::to_vec_pretty(&l.settings) {
                let tmp = prev_of(sf).with_extension("tmp");
                if fs::write(&tmp, json).and_then(|_| fs::rename(&tmp, sf)).is_err() {
                    let _ = fs::remove_file(&tmp);
                }
            }
        }
        if let Some(a) = aside {
            a.discard();
        }
        let zip = l.backup.zip().map(display_path);
        {
            let mut st = lock(&self.0.state);
            if let BackupState::Verified(_) = &l.backup {
                em.boundary(ServiceEvent::BackupProgress(BackupProgress {
                    stage: BackupStage::Verified,
                    done_bytes: l.total_bytes,
                    total_bytes: l.total_bytes,
                }));
            }
            st.active = Active::Job(job.control(), l.flag.clone());
            self.set_phase(&mut st, Phase::Running);
            em.send(Msg::ReleaseJob);
            if l.flag.load(Ordering::SeqCst) {
                job.cancel();
            }
        }
        // The run thread is already waiting; it cannot have gone away.
        let _ = job_tx.send(job);
        Ok(RunStarted {
            folder: display_path(&l.canon),
            total_files: l.total_files,
            total_bytes: l.total_bytes,
            backup_zip: zip,
            resumed: l.resumed,
            already_done: l.already_done,
            backup_opted_out: l.backup == BackupState::OptedOut,
        })
    }

    pub fn pause_run(&self) -> ServiceResult<()> {
        let mut st = lock(&self.0.state);
        match (&st.active, st.phase) {
            (Active::Job(c, _), Phase::Running) => {
                c.pause();
                self.set_phase(&mut st, Phase::Paused);
                Ok(())
            }
            _ => Err(ServiceError::busy("pause", st.phase)),
        }
    }

    pub fn resume_run(&self) -> ServiceResult<()> {
        let mut st = lock(&self.0.state);
        match (&st.active, st.phase) {
            (Active::Job(c, _), Phase::Paused) => {
                c.resume();
                self.set_phase(&mut st, Phase::Running);
                Ok(())
            }
            _ => Err(ServiceError::busy("resume", st.phase)),
        }
    }

    /// Cancels whatever is running: an estimate, the scan or backup of a
    /// run (nothing changed; the partial zip is removed), or the run itself
    /// (files in flight are left untouched; `run_finished` follows).
    pub fn cancel_run(&self) -> ServiceResult<()> {
        let st = lock(&self.0.state);
        match &st.active {
            Active::Flag(f) => f.store(true, Ordering::SeqCst),
            Active::Estimate(t) => t.cancel(),
            Active::Job(c, f) => {
                f.store(true, Ordering::SeqCst);
                c.cancel()
            }
            Active::None => return Err(ServiceError::busy("cancel", st.phase)),
        }
        Ok(())
    }

    // ------------------------------------------------------------- undo

    /// The finished run of this folder that Undo can still restore: its
    /// journal is complete, its backup was verified (not opted out), it was
    /// not fully undone yet, and the zip is still where it was written. A
    /// cheap check only; `undo_run` verifies the zip's SHA-256 before
    /// restoring anything. `None` while a run of this folder is active.
    pub fn find_undoable(&self, path: &str) -> ServiceResult<Option<UndoInfo>> {
        let canon = canonical_folder(path)?;
        {
            let st = lock(&self.0.state);
            if !st.phase.is_quiet() && st.folder.as_deref() == Some(canon.as_path()) {
                return Ok(None);
            }
            if let Some(last) = &st.last {
                if last.folder == canon && last.undone {
                    return Ok(None);
                }
            }
        }
        let (journal, _) = self.journal_paths(&canon)?;
        let Some(v) = JournalView::read(&journal) else { return Ok(None) };
        let BackupState::Verified(info) = &v.backup else { return Ok(None) };
        if !v.complete || !info.zip.is_file() {
            return Ok(None);
        }
        let totals = v.totals();
        Ok(Some(UndoInfo {
            folder: display_path(&canon),
            zip: display_path(&info.zip),
            zip_name: info.zip.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
            started_at: v.started_at.clone(),
            files_replaced: totals.replaced,
            saved_bytes: totals.saved(),
        }))
    }

    /// Restores every file of a finished run from its verified backup zip.
    /// `path: None` undoes this session's last run; `Some(folder)` undoes
    /// that folder's run, from this session or, through its journal, from an
    /// earlier one (see [`Service::find_undoable`]). Emits `undo_progress`.
    pub fn undo_run(&self, path: Option<&str>) -> ServiceResult<RestoreReport> {
        let canon = path.map(canonical_folder).transpose()?;
        let (info, folder) = {
            let st = lock(&self.0.state);
            if !st.phase.is_quiet() {
                return Err(ServiceError::busy("undo", st.phase));
            }
            let from_session = match (&canon, &st.last) {
                (None, last) => last.as_ref(),
                (Some(c), Some(last)) if &last.folder == c => Some(last),
                _ => None,
            };
            let last = match (from_session, &canon) {
                (Some(l), _) => l,
                (None, None) => {
                    return Err(ServiceError::new(code::UNDO_UNAVAILABLE, "There is no finished run to undo."));
                }
                (None, Some(c)) => {
                    let c = c.clone();
                    drop(st);
                    return self.undo_from_journal(&c);
                }
            };
            if last.deleted {
                return Err(ServiceError::new(
                    code::UNDO_UNAVAILABLE,
                    "The safety copy of this run was deleted, so its originals cannot be restored.",
                ));
            }
            if last.undone {
                return Err(ServiceError::new(
                    code::UNDO_UNAVAILABLE,
                    "The originals of this run were already restored.",
                ));
            }
            let BackupState::Verified(info) = &last.backup else {
                return Err(ServiceError::new(
                    code::UNDO_UNAVAILABLE,
                    "This run was started without a backup, so its originals cannot be restored.",
                ));
            };
            (info.clone(), last.folder.clone())
        };
        self.undo_with(info, folder)
    }

    /// Deletes the verified backup zip of a finished run ("Delete safety
    /// copy"). Only the zip the run itself recorded is removed, never while
    /// anything runs. Afterwards the run can no longer be undone. `path:
    /// None` is this session's last run; `Some(folder)` that folder's run
    /// (from its journal, also from an earlier session).
    pub fn delete_backup(&self, path: Option<&str>) -> ServiceResult<()> {
        let canon = path.map(canonical_folder).transpose()?;
        let zip = {
            let st = lock(&self.0.state);
            if !st.phase.is_quiet() {
                return Err(ServiceError::busy("delete the safety copy", st.phase));
            }
            let from_session = match (&canon, &st.last) {
                (None, last) => last.as_ref(),
                (Some(c), Some(last)) if &last.folder == c => Some(last),
                _ => None,
            };
            match from_session {
                Some(last) => match &last.backup {
                    BackupState::Verified(info) => Some(info.zip.clone()),
                    _ => None,
                },
                None => None,
            }
        };
        let zip = match (zip, &canon) {
            (Some(z), _) => z,
            (None, Some(c)) => {
                let (journal, _) = self.journal_paths(c)?;
                match JournalView::read(&journal).map(|v| v.backup) {
                    Some(BackupState::Verified(info)) => info.zip,
                    _ => return Err(ServiceError::new(code::UNDO_UNAVAILABLE, "There is no safety copy of this folder to delete.")),
                }
            }
            (None, None) => return Err(ServiceError::new(code::UNDO_UNAVAILABLE, "There is no safety copy to delete.")),
        };
        if zip.extension().and_then(|e| e.to_str()).map(|e| e.eq_ignore_ascii_case("zip")) != Some(true) {
            return Err(ServiceError::new(code::INTERNAL, "The safety copy is not a zip file, so it was left alone."));
        }
        remove_if_exists(&zip).map_err(|e| io_err(code::IO, "Cannot delete the safety copy", &zip, e))?;
        if let Some(last) = lock(&self.0.state).last.as_mut().filter(|l| canon.as_ref().map_or(true, |c| &l.folder == c)) {
            last.summary.undo_available = false;
            last.deleted = true;
        }
        Ok(())
    }

    // ------------------------------------------------------------- previews

    /// Thumbnails of the folder for the pictures orbiting the black hole.
    pub fn thumbnails(&self, path: &str, recursive: bool) -> ServiceResult<Vec<String>> {
        let canon = canonical_folder(path)?;
        if !lock(&self.0.state).phase.is_quiet() {
            return Ok(Vec::new());
        }
        Ok(preview::thumbnails(&canon, self.deep(&canon, recursive), self.picks(&canon)))
    }

    /// A before/after pair of the `n`-th compressed image of this folder's run.
    pub fn compare(&self, path: &str, n: u64, zoom: bool) -> ServiceResult<Option<Comparison>> {
        let canon = canonical_folder(path)?;
        let from_session = {
            let st = lock(&self.0.state);
            if !st.phase.is_quiet() {
                return Err(ServiceError::busy("compare", st.phase));
            }
            st.last.as_ref().filter(|l| l.folder == canon && !l.deleted && !l.undone).map(|l| l.backup.clone())
        };
        let backup = match from_session {
            Some(b) => Some(b),
            None => JournalView::read(&self.journal_paths(&canon)?.0).map(|v| v.backup),
        };
        Ok(match backup {
            Some(BackupState::Verified(info)) => preview::compare(&info.zip, &canon, n, zoom),
            _ => None,
        })
    }

    /// Ends an interrupted run for good: what was compressed stays, nothing
    /// is offered for resume again, and Undo / "delete safety copy" work.
    pub fn close_run(&self, path: &str) -> ServiceResult<()> {
        let canon = canonical_folder(path)?;
        let st = lock(&self.0.state);
        if !st.phase.is_quiet() {
            return Err(ServiceError::busy("close the run", st.phase));
        }
        let (journal, _) = self.journal_paths(&canon)?;
        if JournalView::read(&journal).is_some_and(|v| v.resumable()) {
            use std::io::Write;
            // The leading newline ends a line a crash may have torn.
            fs::OpenOptions::new()
                .append(true)
                .open(&journal)
                .and_then(|mut f| f.write_all(b"\n{\"type\":\"end\",\"cancelled\":0,\"not_processed\":0}\n"))
                .map_err(|e| io_err(code::JOURNAL, "Cannot close the run in", &journal, e))?;
        }
        drop(st);
        Ok(())
    }

    /// Before the app exits: stops whatever runs, leaving no half-written
    /// file behind, so the next start can pick the run up. A restore is
    /// allowed to finish.
    pub fn wind_down(&self) {
        preview::stop_thumbnails();
        let end = std::time::Instant::now() + Duration::from_secs(20);
        loop {
            let phase = lock(&self.0.state).phase;
            if phase.is_quiet() {
                return;
            }
            if phase != Phase::Undoing {
                let _ = self.cancel_run();
                if std::time::Instant::now() > end {
                    return;
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Undo of a run that is not this session's: from the folder's journal.
    fn undo_from_journal(&self, canon: &Path) -> ServiceResult<RestoreReport> {
        let unavailable = |m: &str| ServiceError::new(code::UNDO_UNAVAILABLE, m.to_string());
        let (journal, _) = self.journal_paths(canon)?;
        let v = JournalView::read(&journal).ok_or_else(|| unavailable("There is no finished run of this folder to undo."))?;
        let BackupState::Verified(info) = &v.backup else {
            return Err(unavailable("This run was started without a backup, so its originals cannot be restored."));
        };
        if !v.complete {
            return Err(unavailable(
                "The last run of this folder did not finish. Resume it first, or undo it from its summary.",
            ));
        }
        // restore() explains a missing zip or folder; the zip's SHA-256 is
        // verified before anything is written.
        self.undo_with(info.clone(), canon.to_path_buf())
    }

    fn undo_with(&self, info: BackupInfo, folder: PathBuf) -> ServiceResult<RestoreReport> {
        self.op("undo", Phase::Undoing, Active::None, || {
            let rep = self.restore(&info, &folder)?;
            if let Ok((journal, settings_file)) = self.journal_paths(&folder) {
                // A run discarded earlier must never come back.
                let _ = remove_if_exists(&prev_of(&journal));
                let _ = remove_if_exists(&prev_of(&settings_file));
                if rep.failures.is_empty() {
                    // Fully restored: the run can be neither resumed nor
                    // undone again. Its journal and settings go (zip stays).
                    let _ = remove_if_exists(&journal);
                    let _ = remove_if_exists(&settings_file);
                }
            }
            // With failures the run stays undoable: the user can fix the
            // cause (a file open elsewhere, ...) and press Undo again.
            if rep.failures.is_empty() {
                if let Some(last) = lock(&self.0.state).last.as_mut().filter(|l| l.folder == folder) {
                    last.undone = true;
                    last.summary.undo_available = false;
                }
            }
            Ok(rep)
        })
    }

    fn restore(&self, info: &BackupInfo, folder: &Path) -> ServiceResult<RestoreReport> {
        let shown = display_path(folder);
        let zip = display_path(&info.zip);
        if !info.zip.is_file() {
            return Err(ServiceError::new(
                code::UNDO_UNAVAILABLE,
                format!(
                    "The backup zip {zip} is no longer there. If you moved or renamed it, put it back at that \
                     path and try Undo again. Nothing was restored."
                ),
            ));
        }
        if !folder.is_dir() {
            return Err(ServiceError::new(
                code::UNDO_UNAVAILABLE,
                format!(
                    "The folder {shown} is no longer there. The backup can only restore to the place it was \
                     made from: if you moved or renamed the folder after the run, move it back (or rename it \
                     back) to {shown} and try Undo again. Nothing was restored."
                ),
            ));
        }
        self.em().send(Msg::Reset { base: Progress { done: 0, total: 0, saved_bytes: 0 } });
        let tx = self.em().sender();
        let progress = move |done: u64, total: u64| {
            let _ = tx.send(Msg::Undo(Count { done, total }));
        };
        let rep = backup::restore(info, folder, progress).map_err(|e| match e {
            squeeze_core::Error::Backup(m) if m.contains("this backup was made of") => ServiceError::new(
                code::UNDO_UNAVAILABLE,
                format!(
                    "{m}. The backup only restores to the folder it was made from: if you moved or renamed \
                     the folder, move it back (or rename it back) and try Undo again."
                ),
            ),
            squeeze_core::Error::Backup(m) => {
                ServiceError::new(code::RESTORE_FAILED, format!("Undo could not run, nothing was restored: {m}"))
            }
            e => ServiceError::new(code::RESTORE_FAILED, format!("Undo could not run, nothing was restored: {e}")),
        })?;
        self.em().sync();
        Ok(RestoreReport {
            folder: shown,
            zip,
            restored: rep.restored,
            failures: rep.failures.iter().map(|(p, m)| PathMessage { path: display_path(p), message: m.clone() }).collect(),
        })
    }

    // ------------------------------------------------------------- resume after a crash

    /// The interrupted run of this folder (crash, cancel or full disk) that
    /// [`Service::resume_interrupted`] can continue, if any.
    pub fn find_resumable(&self, path: &str) -> ServiceResult<Option<ResumeInfo>> {
        let canon = canonical_folder(path)?;
        {
            let st = lock(&self.0.state);
            if !st.phase.is_quiet() && st.folder.as_deref() == Some(canon.as_path()) {
                return Ok(None);
            }
        }
        let Some(v) = self.resumable_run(&canon)? else { return Ok(None) };
        let (_, settings_file) = self.journal_paths(&canon)?;
        let Some(settings) = read_settings(&settings_file) else { return Ok(None) };
        Ok(Some(ResumeInfo {
            folder: display_path(&canon),
            started_at: v.started_at.clone(),
            total_files: v.files.len() as u64,
            done_files: v.done_count(),
            remaining_files: v.remaining(),
            saved_bytes: v.totals().saved(),
            backup_zip: v.backup.zip().map(display_path),
            backup_opted_out: v.backup == BackupState::OptedOut,
            settings,
        }))
    }

    /// Continues the interrupted run of this folder with its original
    /// settings and backup (re-verified for the files still to do).
    pub fn resume_interrupted(&self, path: &str) -> ServiceResult<RunStarted> {
        let flag = Arc::new(AtomicBool::new(false));
        let back = self.begin("resume a run", Phase::Scanning, Active::Flag(flag.clone()))?;
        let r = guarded("resume a run", || self.prepare_resume(path, flag).and_then(|l| self.launch(l)));
        if r.is_err() {
            self.end(back);
        }
        r
    }

    fn prepare_resume(&self, path: &str, flag: Arc<AtomicBool>) -> ServiceResult<Launch> {
        let canon = canonical_folder(path)?;
        lock(&self.0.state).folder = Some(canon.clone());
        let (journal, settings_file) = self.journal_paths(&canon)?;
        let not_resumable = |why: &str| ServiceError::new(code::NOT_RESUMABLE, why.to_string());
        let v = JournalView::read(&journal).ok_or_else(|| not_resumable("There is no interrupted run for this folder."))?;
        if !v.resumable() {
            return Err(not_resumable("The last run of this folder already finished; there is nothing to resume."));
        }
        let settings: Settings = fs::read(&settings_file)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .ok_or_else(|| not_resumable("The settings of the interrupted run are missing; start a new run instead."))?;
        let todo = scheduler::resume_from_journal(&journal)
            .ok_or_else(|| not_resumable("The progress log of the interrupted run cannot be read."))?;
        let done = v.done_count();
        let earlier = v.totals();
        self.em().send(Msg::Reset { base: Progress { done, total: done, saved_bytes: earlier.saved() } });
        if v.backup != BackupState::OptedOut {
            let mut st = lock(&self.0.state);
            Self::check_flag(&flag)?;
            self.set_phase(&mut st, Phase::BackingUp);
        }
        Ok(Launch {
            canon,
            total_files: v.files.len() as u64,
            total_bytes: v.files.iter().map(|f| f.size).sum(),
            files: todo,
            settings,
            journal,
            settings_file: None,
            backup: v.backup.clone(),
            flag,
            resumed: true,
            already_done: done,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_path_strips_extended_prefix() {
        assert_eq!(display_str(r"\\?\C:\Photos\a.jpg"), r"C:\Photos\a.jpg");
        assert_eq!(display_str(r"\\?\UNC\server\share\x.png"), r"\\server\share\x.png");
        assert_eq!(display_str(r"C:\plain"), r"C:\plain");
        assert_eq!(display_str("/home/u/p.jpg"), "/home/u/p.jpg");
        assert_eq!(display_path(Path::new(r"\\?\D:\v.mp4")), r"D:\v.mp4");
    }

    #[test]
    fn error_codes_are_stable() {
        assert_eq!(
            ERROR_CODES,
            &[
                "busy",
                "no_backup",
                "backup_failed",
                "bad_folder",
                "undo_unavailable",
                "restore_failed",
                "cancelled",
                "journal",
                "not_resumable",
                "resumable_exists",
                "bad_preset",
                "io",
                "internal",
            ]
        );
    }

    #[test]
    fn folder_key_is_stable_and_distinct() {
        let a = folder_key(Path::new("/a/b"));
        assert_eq!(a, folder_key(Path::new("/a/b")));
        assert_ne!(a, folder_key(Path::new("/a/c")));
        assert_eq!(a.len(), 32);
    }

    #[test]
    fn dto_json_shapes() {
        let c = serde_json::to_value(BackupChoice::OptOut { confirmed: true }).unwrap();
        assert_eq!(c, serde_json::json!({"type": "opt_out", "confirmed": true}));
        assert_eq!(serde_json::to_value(BackupChoice::Create).unwrap(), serde_json::json!({"type": "create"}));
        assert_eq!(serde_json::to_value(Phase::BackingUp).unwrap(), serde_json::json!("backing_up"));
        let e = ServiceEvent::Progress(Progress { done: 1, total: 2, saved_bytes: 3 });
        assert_eq!(serde_json::to_value(&e).unwrap(), serde_json::json!({"done": 1, "total": 2, "saved_bytes": 3}));
    }
}
