//! Runs [`process_file`] over many files on a pool of worker threads, with
//! pause / resume / cancel and a crash-safe journal.
//!
//! # Safety rules enforced here
//!
//! * **Backup guard.** A [`Job`] can only be started with a
//!   [`BackupState`]: either `Verified(info)`, in which case the zip is
//!   re-verified against the files before anything starts (a failure is an
//!   `Err` and nothing is started, no journal written), or an explicit
//!   `OptedOut`, which is written into the journal header.
//! * **Cancel.** [`Job::cancel`] stops dispatching, cancels the job's
//!   [`CancelToken`] (every in-flight sidecar is killed, see
//!   [`crate::tool::Tool::run`]), waits for the workers and reports the
//!   interrupted files as `cancelled`. The pipeline removes its temp files
//!   and never renames once cancelled, so originals stay as they were.
//! * **Disk full.** The first `Failed` outcome whose message starts with
//!   [`DISK_FULL`] stops the run the same way, with
//!   `stopped_reason = Some(StopReason::DiskFull)`.
//! * **Panics** in a compressor (or anywhere in the per-file work) become
//!   `Failed("internal error: ...")` for that file; the run continues.
//! * **Orphan temps** left by a crash (`.<stem>.squeeze-<tag>-<pid>-<n>[.ext]`
//!   regular files of a process that is no longer running) are removed from
//!   the files' directories at start. Nothing else is ever removed.
//!
//! # Scheduling
//!
//! `workers` threads take files from one queue. Videos come first, largest
//! first (long encodes start early and do not end up as a lone tail), then
//! every other file in the given order. At most `video_workers` videos run
//! at once (default `min(2, workers)`, 1 when a hardware encoder was
//! detected); free workers take images meanwhile. Each software encode is
//! limited to `max(1, cores / video_workers)` threads. Each file's temp
//! directory is its parent directory (same volume, atomic rename).
//!
//! Pause stops dispatching new files; files in flight finish. Events are
//! delivered from worker threads (and from the thread calling
//! pause/resume), never while the scheduler's lock is held, so a callback
//! may call [`JobControl`] methods.
//!
//! # Journal
//!
//! Append-only JSON lines. Line 1 is the header (version, start time,
//! settings hash, backup state and every file with its scanned size and
//! mtime), written and fsynced before any file is touched. Then one line per
//! finished file (path, outcome and, when replaced, the new size and
//! mtime), each fsynced before the file is reported, plus `resume` and `end`
//! lines. Cancelled files are not recorded. [`resume_from_journal`] returns
//! the header's files that are not recorded as done (`Replaced` or
//! `Skipped`; `Failed` files are tried again). Unparseable lines after the
//! header (a line torn by a crash) are ignored; an unreadable header makes
//! the journal unusable (`None`).
//!
//! Starting a job with a journal that already exists resumes that run: the
//! given files must belong to it, files recorded as done are never processed
//! again (reported in `Summary::already_done`), the backup state must be
//! the same as in the header and is re-verified (for the files still to be
//! processed), and a `resume` line is appended.

use crate::backup::{self, BackupInfo};
use crate::cancel::{self, CancelToken};
use crate::compressor::Registry;
use crate::pipeline::{panic_message, process_file, DISK_FULL};
use crate::{adapters, Error, FileEntry, FileKind, Outcome, Result, Settings, SkipReason};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::SystemTime;

/// Journal format version written in the header.
pub const JOURNAL_VERSION: u32 = 1;

/// How the originals are protected for this run. There is no third option:
/// a job that may modify files cannot be started without one of these.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BackupState {
    /// A backup zip, verified again by [`Job::start`] before anything runs.
    Verified(BackupInfo),
    /// The user explicitly chose to run without a backup.
    OptedOut,
}

impl BackupState {
    /// The backup zip, for "Undo / Restore originals".
    pub fn zip(&self) -> Option<&Path> {
        match self {
            BackupState::Verified(i) => Some(&i.zip),
            BackupState::OptedOut => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// A file finished (also sent for files interrupted by a cancel, with
    /// `Skipped(Cancelled)`).
    FileDone { path: PathBuf, outcome: Outcome },
    /// `done` of `total` files finished; `saved` bytes saved so far.
    Progress { done: u64, total: u64, saved: u64 },
    Paused,
    Resumed,
    /// Sent once, after every worker stopped and the summary is ready.
    Finished,
}

/// Why a run stopped before every file was processed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum StopReason {
    /// [`Job::cancel`] was called.
    Cancelled,
    /// A file failed because the disk is full.
    DiskFull,
    /// The journal could not be written; the run stopped so that a later
    /// resume cannot process a file twice.
    JournalFailed(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Summary {
    pub replaced: u64,
    pub skipped: Vec<(PathBuf, SkipReason)>,
    pub failed: Vec<(PathBuf, String)>,
    /// Sum of the original sizes of the replaced files.
    pub bytes_before: u64,
    /// Sum of the new sizes of the replaced files.
    pub bytes_after: u64,
    /// Files that were in progress when the run was cancelled or stopped
    /// (originals untouched; they are processed again on resume).
    pub cancelled: u64,
    /// Every file without a result in this run: the cancelled ones plus the
    /// ones never started. Each original is untouched.
    pub not_processed: Vec<PathBuf>,
    /// Files skipped because the resumed journal records them as done.
    pub already_done: Vec<PathBuf>,
    pub stopped_reason: Option<StopReason>,
    /// The backup this run was protected by (for undo).
    pub backup: BackupState,
    pub journal: PathBuf,
}

/// Worker counts. `Job::start` uses `video_workers: None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JobOptions {
    /// Worker threads (at least 1).
    pub workers: usize,
    /// Videos processed at once; `None` = `min(2, workers)`, or 1 when a
    /// hardware encoder was detected.
    pub video_workers: Option<usize>,
}

// ------------------------------------------------------------------ journal

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Record {
    Header {
        version: u32,
        started_at: String,
        settings_hash: String,
        backup: BackupState,
        files: Vec<FileEntry>,
    },
    Resume {
        at: String,
        settings_hash: String,
        backup: BackupState,
    },
    File {
        path: PathBuf,
        outcome: Outcome,
        #[serde(default)]
        after_size: Option<u64>,
        #[serde(default)]
        after_mtime: Option<SystemTime>,
    },
    End {
        at: String,
        replaced: u64,
        skipped: u64,
        failed: u64,
        cancelled: u64,
        not_processed: u64,
        stopped_reason: Option<StopReason>,
    },
}

struct Parsed {
    backup: BackupState,
    files: Vec<FileEntry>,
    /// Paths recorded as done.
    done: HashSet<PathBuf>,
}

fn is_done(o: &Outcome) -> bool {
    match o {
        Outcome::Replaced { .. } => true,
        Outcome::Skipped(r) => *r != SkipReason::Cancelled,
        Outcome::Failed(_) => false,
    }
}

fn read_journal(path: &Path) -> Option<Parsed> {
    let bytes = fs::read(path).ok()?;
    let mut lines = bytes.split(|&b| b == b'\n');
    let header = lines.next()?;
    let Ok(Record::Header { version, backup, files, .. }) = serde_json::from_slice::<Record>(header) else {
        return None;
    };
    if version != JOURNAL_VERSION {
        return None;
    }
    let mut done = HashSet::new();
    for line in lines {
        // A torn or otherwise unreadable line is ignored.
        if let Ok(Record::File { path, outcome, .. }) = serde_json::from_slice::<Record>(line) {
            if is_done(&outcome) {
                done.insert(path);
            }
        }
    }
    Some(Parsed { backup, files, done })
}

/// The journaled run's files that are not yet recorded as done, with their
/// scanned size and mtime. `None` if the journal is missing or its header
/// is unreadable.
pub fn resume_from_journal(journal: &Path) -> Option<Vec<FileEntry>> {
    let p = read_journal(journal)?;
    Some(p.files.into_iter().filter(|f| !p.done.contains(&f.path)).collect())
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339()
}

fn settings_hash(s: &Settings) -> String {
    let j = serde_json::to_vec(s).unwrap_or_default();
    Sha256::digest(&j).iter().map(|b| format!("{b:02x}")).collect()
}

fn journal_err(path: &Path, e: impl std::fmt::Display) -> Error {
    Error::Journal(format!("journal {}: {e}", path.display()))
}

struct Journal {
    file: File,
    path: PathBuf,
    flushed: std::time::Instant,
}

impl Journal {
    fn append(&mut self, r: &Record) -> Result<()> {
        let mut line = serde_json::to_vec(r).map_err(|e| journal_err(&self.path, e))?;
        line.push(b'\n');
        self.file.write_all(&line).map_err(|e| journal_err(&self.path, e))?;
        // Flushed about once a second, not after every file.
        if self.flushed.elapsed().as_secs() >= 1 {
            self.flushed = std::time::Instant::now();
            self.file.sync_data().map_err(|e| journal_err(&self.path, e))?;
        }
        Ok(())
    }
}

fn sync_dir_of(p: &Path) {
    #[cfg(unix)]
    if let Some(d) = p.parent().map(|d| if d.as_os_str().is_empty() { Path::new(".") } else { d }) {
        if let Ok(f) = File::open(d) {
            let _ = f.sync_all();
        }
    }
    #[cfg(not(unix))]
    let _ = p;
}

// ------------------------------------------------------------------ orphan temps

/// Tags used in temp names by the pipeline (`tmp`), the adapters' staged
/// outputs and restore. Only names with one of these are ever removed.
const TEMP_TAGS: [&str; 11] = ["tmp", "video", "png", "quant", "webp", "jpeg", "ppm", "gif", "img", "heic", "restore"];

/// Tags of work folders (pipeline HEIC decode views, HEIC adapter work):
/// `.<stem>.squeeze-<tag>-<pid>-<n>`, removed with their contents.
const DIR_TAGS: [&str; 2] = ["view", "work"];

/// The pid in a temp name of the exact form
/// `.<stem>.squeeze-<tag>-<pid>-<n>` optionally followed by `.<ext>` (no
/// further dot); `None` for every other name.
pub fn temp_name_pid(name: &str) -> Option<u32> {
    temp_name_parts(name).filter(|(_, dir)| !dir).map(|(pid, _)| pid)
}

/// `(pid, is a work-folder tag)` for a name of the exact temp form with a
/// file tag ([`TEMP_TAGS`]) or a folder tag ([`DIR_TAGS`], no extension).
fn temp_name_parts(name: &str) -> Option<(u32, bool)> {
    const MARK: &str = ".squeeze-";
    let rest = name.strip_prefix('.')?;
    let k = rest.rfind(MARK)?;
    if k == 0 {
        return None; // empty stem
    }
    let tail = &rest[k + MARK.len()..];
    let (tag, tail) = tail.split_once('-')?;
    let dir = DIR_TAGS.contains(&tag);
    if !dir && !TEMP_TAGS.contains(&tag) {
        return None;
    }
    let (pid, tail) = tail.split_once('-')?;
    let (n, ext) = match tail.find('.') {
        Some(i) => (&tail[..i], &tail[i..]),
        None => (tail, ""),
    };
    let digits = |s: &str| !s.is_empty() && s.len() <= 20 && s.bytes().all(|b| b.is_ascii_digit());
    if !digits(pid) || !digits(n) || ext[ext.len().min(1)..].contains('.') || (dir && !ext.is_empty()) {
        return None;
    }
    Some((pid.parse().ok()?, dir))
}

#[cfg(unix)]
pub(crate) fn process_alive(pid: u32) -> bool {
    let Ok(p) = i32::try_from(pid) else { return false };
    if p <= 0 {
        return true; // never a real temp owner; do not touch
    }
    let r = unsafe { libc::kill(p, 0) };
    r == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(windows)]
pub(crate) fn process_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ACCESS_DENIED};
    use windows_sys::Win32::System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    const STILL_ACTIVE: u32 = 259;
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return GetLastError() == ERROR_ACCESS_DENIED;
        }
        let mut code = 0u32;
        let ok = GetExitCodeProcess(h, &mut code) != 0;
        CloseHandle(h);
        !ok || code == STILL_ACTIVE
    }
}

/// Removes leftovers of crashed runs from `dirs` (not recursive): regular
/// files (not links, not directories) whose name has the exact temp form
/// (see [`temp_name_pid`]), and work folders (not links) of the form
/// `.<stem>.squeeze-view|work-<pid>-<n>` with their contents, whose process
/// is no longer running (never this process's own). Returns the removed
/// paths.
pub fn remove_orphan_temps<'a>(dirs: impl IntoIterator<Item = &'a Path>) -> Vec<PathBuf> {
    let me = std::process::id();
    let mut removed = Vec::new();
    let mut seen = HashSet::new();
    for dir in dirs {
        if !seen.insert(dir.to_path_buf()) {
            continue;
        }
        let Ok(rd) = fs::read_dir(dir) else { continue };
        for e in rd.flatten() {
            let name = e.file_name();
            let Some((pid, dir)) = name.to_str().and_then(temp_name_parts) else { continue };
            if pid == me || process_alive(pid) {
                continue;
            }
            let p = e.path();
            let Ok(m) = fs::symlink_metadata(&p) else { continue };
            let gone = if dir {
                m.file_type().is_dir() && fs::remove_dir_all(&p).is_ok()
            } else {
                m.file_type().is_file() && fs::remove_file(&p).is_ok()
            };
            if gone {
                removed.push(p);
            }
        }
    }
    removed
}

// ------------------------------------------------------------------ job

type Callback = Box<dyn Fn(Event) + Send + Sync>;

struct State {
    queue: VecDeque<usize>,
    paused: bool,
    stop: Option<StopReason>,
    finished: bool,
    active_video: usize,
    done: u64,
    saved: u64,
    results: Vec<Option<Outcome>>,
}

struct Shared {
    files: Vec<FileEntry>,
    reg: Arc<Registry>,
    settings: Settings,
    state: Mutex<State>,
    cv: Condvar,
    token: CancelToken,
    journal: Mutex<Journal>,
    on_event: Callback,
    total: u64,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Shared {
    /// Delivers an event. Never called with `state` locked; a panicking
    /// callback does not take a worker down.
    fn emit(&self, e: Event) {
        let _ = catch_unwind(AssertUnwindSafe(|| (self.on_event)(e)));
    }

    fn stop(&self, st: &mut State, why: StopReason) {
        if st.stop.is_none() && !st.finished {
            st.stop = Some(why);
            self.token.cancel();
            self.cv.notify_all();
        }
    }
}

/// Pause / resume / cancel handle for a running [`Job`]; cheap to clone and
/// safe to use from an event callback.
#[derive(Clone)]
pub struct JobControl(Arc<Shared>);

impl JobControl {
    /// Stops dispatching new files; files in flight finish.
    pub fn pause(&self) {
        let changed = {
            let mut st = lock(&self.0.state);
            let c = !st.paused && st.stop.is_none() && !st.finished;
            st.paused |= c;
            c
        };
        if changed {
            self.0.emit(Event::Paused);
        }
    }

    pub fn resume(&self) {
        let changed = {
            let mut st = lock(&self.0.state);
            let c = st.paused;
            st.paused = false;
            self.0.cv.notify_all();
            c
        };
        if changed {
            self.0.emit(Event::Resumed);
        }
    }

    /// Stops dispatching and kills the tools of the files in flight.
    pub fn cancel(&self) {
        let mut st = lock(&self.0.state);
        self.0.stop(&mut st, StopReason::Cancelled);
    }

    pub fn is_paused(&self) -> bool {
        lock(&self.0.state).paused
    }
}

/// A running compression job. Dropping it without [`Job::join`] lets it run
/// to the end in the background.
pub struct Job {
    control: JobControl,
    handle: JoinHandle<Summary>,
}

struct Plan {
    todo: Vec<FileEntry>,
    already_done: Vec<PathBuf>,
    journal: Journal,
}

impl Job {
    /// Starts processing `files` (see the module docs). Returns `Err`, with
    /// nothing started, when the backup does not verify, the journal cannot
    /// be written, or an existing journal cannot be resumed.
    pub fn start(
        files: Vec<FileEntry>,
        reg: Arc<Registry>,
        s: Settings,
        journal: PathBuf,
        workers: usize,
        backup: BackupState,
        on_event: impl Fn(Event) + Send + Sync + 'static,
    ) -> Result<Job> {
        Job::start_with(files, reg, s, journal, JobOptions { workers, video_workers: None }, backup, on_event)
    }

    /// [`Job::start`] with explicit worker counts.
    pub fn start_with(
        files: Vec<FileEntry>,
        reg: Arc<Registry>,
        s: Settings,
        journal: PathBuf,
        opts: JobOptions,
        backup: BackupState,
        on_event: impl Fn(Event) + Send + Sync + 'static,
    ) -> Result<Job> {
        let mut uniq = HashSet::new();
        let files: Vec<FileEntry> = files.into_iter().filter(|f| uniq.insert(f.path.clone())).collect();
        let plan = prepare(files, &s, &journal, &backup)?;
        remove_orphan_temps(plan.todo.iter().map(|f| parent_of(&f.path)));

        let workers = opts.workers.max(1);
        let mut order: Vec<usize> = (0..plan.todo.len()).collect();
        let is_video = |f: &FileEntry| f.kind == FileKind::Video;
        // Videos first, largest first; then the rest in the given order.
        order.sort_by_key(|&i| {
            let f = &plan.todo[i];
            if is_video(f) {
                (0, u64::MAX - f.size, i)
            } else {
                (1, 0, i)
            }
        });
        let has_video = plan.todo.iter().any(is_video) && s.videos;
        let total = plan.todo.len() as u64;
        let n = plan.todo.len();
        let shared = Arc::new(Shared {
            files: plan.todo,
            reg,
            settings: s,
            state: Mutex::new(State {
                queue: order.into(),
                paused: false,
                stop: None,
                finished: false,
                active_video: 0,
                done: 0,
                saved: 0,
                results: vec![None; n],
            }),
            cv: Condvar::new(),
            token: CancelToken::new(),
            journal: Mutex::new(plan.journal),
            on_event: Box::new(on_event),
            total,
        });
        let sh = shared.clone();
        let already_done = plan.already_done;
        let handle = std::thread::Builder::new()
            .name("squeeze-job".into())
            .spawn(move || coordinate(sh, workers, opts.video_workers, has_video, already_done, backup, journal))
            .map_err(Error::Io)?;
        Ok(Job { control: JobControl(shared), handle })
    }

    pub fn control(&self) -> JobControl {
        self.control.clone()
    }

    pub fn pause(&self) {
        self.control.pause()
    }

    pub fn resume(&self) {
        self.control.resume()
    }

    pub fn cancel(&self) {
        self.control.cancel()
    }

    /// Waits for the run to end and returns its summary.
    pub fn join(self) -> Summary {
        self.handle.join().unwrap_or_else(|_| panic!("the scheduler thread panicked"))
    }
}

fn parent_of(p: &Path) -> &Path {
    match p.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => Path::new("."),
    }
}

fn same_as_scanned(f: &FileEntry) -> bool {
    fs::symlink_metadata(&f.path).is_ok_and(|m| m.len() == f.size && m.modified().ok() == Some(f.mtime))
}

/// Verifies the backup and opens (or resumes) the journal. Nothing on disk
/// is changed when this fails, except that a new journal is only created
/// after the backup verified.
fn prepare(files: Vec<FileEntry>, s: &Settings, journal: &Path, backup: &BackupState) -> Result<Plan> {
    let existing = fs::metadata(journal).map(|m| m.len() > 0).unwrap_or(false);
    if !existing {
        if let BackupState::Verified(info) = backup {
            backup::verify_backup(info, &files)?;
        }
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(journal)
            .map_err(|e| journal_err(journal, e))?;
        let header = Record::Header {
            version: JOURNAL_VERSION,
            started_at: now(),
            settings_hash: settings_hash(s),
            backup: backup.clone(),
            files: files.clone(),
        };
        let mut line = serde_json::to_vec(&header).map_err(|e| journal_err(journal, e))?;
        line.push(b'\n');
        let written = f.write_all(&line).and_then(|_| f.sync_all());
        if let Err(e) = written {
            drop(f);
            let _ = fs::remove_file(journal);
            return Err(journal_err(journal, e));
        }
        sync_dir_of(journal);
        return Ok(Plan { todo: files, already_done: Vec::new(), journal: Journal { file: f, path: journal.into(), flushed: std::time::Instant::now() } });
    }

    // Resume an existing run.
    let parsed = read_journal(journal)
        .ok_or_else(|| journal_err(journal, "exists but is not a readable journal; choose another journal file"))?;
    if parsed.backup != *backup {
        return Err(journal_err(journal, "was started with a different backup; pass the same backup to resume"));
    }
    let known: HashMap<&Path, &FileEntry> = parsed.files.iter().map(|f| (f.path.as_path(), f)).collect();
    let mut todo = Vec::new();
    let mut already_done = Vec::new();
    for f in files {
        if !known.contains_key(f.path.as_path()) {
            return Err(journal_err(journal, format!("{} is not part of the journaled run", f.path.display())));
        }
        if parsed.done.contains(&f.path) {
            already_done.push(f.path);
        } else {
            todo.push(f);
        }
    }
    if let BackupState::Verified(info) = backup {
        // Files that differ from their scan are refused by the pipeline
        // anyway (never modified), so only the others need a backup copy.
        let unchanged: Vec<FileEntry> = todo.iter().filter(|f| same_as_scanned(f)).cloned().collect();
        backup::verify_backup_covers(info, &unchanged)?;
    }
    let mut f = OpenOptions::new().read(true).append(true).open(journal).map_err(|e| journal_err(journal, e))?;
    // Terminate a line torn by a crash so the next record stays readable.
    let len = f.metadata().map_err(|e| journal_err(journal, e))?.len();
    let mut last = [0u8; 1];
    if len > 0 {
        f.seek(SeekFrom::Start(len - 1)).and_then(|_| f.read_exact(&mut last)).map_err(|e| journal_err(journal, e))?;
        if last[0] != b'\n' {
            f.write_all(b"\n").map_err(|e| journal_err(journal, e))?;
        }
    }
    let mut j = Journal { file: f, path: journal.into(), flushed: std::time::Instant::now() };
    j.append(&Record::Resume { at: now(), settings_hash: settings_hash(s), backup: backup.clone() })?;
    Ok(Plan { todo, already_done, journal: j })
}

fn coordinate(
    sh: Arc<Shared>,
    workers: usize,
    video_workers: Option<usize>,
    has_video: bool,
    already_done: Vec<PathBuf>,
    backup: BackupState,
    journal: PathBuf,
) -> Summary {
    let video_limit = match video_workers {
        Some(n) => n.max(1),
        None if has_video && cancel::with_token(&sh.token, adapters::video::hw_encoder_available) => 1,
        None => workers.min(2),
    };
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    let video_threads = (cores / video_limit).max(1);

    let handles: Vec<JoinHandle<()>> = (0..workers)
        .filter_map(|i| {
            let sh = sh.clone();
            std::thread::Builder::new()
                .name(format!("squeeze-worker-{i}"))
                .spawn(move || work(&sh, video_limit, video_threads))
                .ok()
        })
        .collect();
    if handles.is_empty() {
        // Could not start a single thread: work on this one.
        work(&sh, video_limit, video_threads);
    }
    for h in handles {
        let _ = h.join();
    }

    let summary = {
        let mut st = lock(&sh.state);
        st.finished = true;
        let mut sum = Summary {
            replaced: 0,
            skipped: Vec::new(),
            failed: Vec::new(),
            bytes_before: 0,
            bytes_after: 0,
            cancelled: 0,
            not_processed: Vec::new(),
            already_done,
            stopped_reason: None,
            backup,
            journal,
        };
        for (f, r) in sh.files.iter().zip(&st.results) {
            match r {
                Some(Outcome::Replaced { before, after }) => {
                    sum.replaced += 1;
                    sum.bytes_before += before;
                    sum.bytes_after += after;
                }
                Some(Outcome::Skipped(SkipReason::Cancelled)) => {
                    sum.cancelled += 1;
                    sum.not_processed.push(f.path.clone());
                }
                Some(Outcome::Skipped(r)) => sum.skipped.push((f.path.clone(), *r)),
                Some(Outcome::Failed(m)) => sum.failed.push((f.path.clone(), m.clone())),
                None => sum.not_processed.push(f.path.clone()),
            }
        }
        sum.stopped_reason = match st.stop.take() {
            Some(StopReason::Cancelled) if sum.not_processed.is_empty() => None,
            r => r,
        };
        sum
    };
    let _ = lock(&sh.journal).append(&Record::End {
        at: now(),
        replaced: summary.replaced,
        skipped: summary.skipped.len() as u64,
        failed: summary.failed.len() as u64,
        cancelled: summary.cancelled,
        not_processed: summary.not_processed.len() as u64,
        stopped_reason: summary.stopped_reason.clone(),
    });
    sh.emit(Event::Finished);
    summary
}

/// Takes the next runnable file, waiting while paused or while only videos
/// are left and all video slots are busy. `None` when the worker should
/// exit.
fn next(sh: &Shared, video_limit: usize) -> Option<usize> {
    let mut st = lock(&sh.state);
    loop {
        if st.stop.is_some() || st.queue.is_empty() {
            return None;
        }
        if !st.paused {
            let free_video = st.active_video < video_limit;
            let pos = st.queue.iter().position(|&i| free_video || sh.files[i].kind != FileKind::Video);
            if let Some(p) = pos {
                let i = st.queue.remove(p)?;
                if sh.files[i].kind == FileKind::Video {
                    st.active_video += 1;
                }
                return Some(i);
            }
        }
        st = sh.cv.wait(st).unwrap_or_else(|e| e.into_inner());
    }
}

fn work(sh: &Shared, video_limit: usize, video_threads: usize) {
    while let Some(i) = next(sh, video_limit) {
        let entry = &sh.files[i];
        let video = entry.kind == FileKind::Video;
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            cancel::with_token(&sh.token, || {
                let temp_dir = parent_of(&entry.path);
                if video {
                    adapters::video::with_encoder_threads(video_threads, || {
                        process_file(entry, &sh.reg, &sh.settings, temp_dir)
                    })
                } else {
                    process_file(entry, &sh.reg, &sh.settings, temp_dir)
                }
            })
        }))
        .unwrap_or_else(|p| Outcome::Failed(format!("internal error: {}", panic_message(p.as_ref()))));

        // Journal first (fsynced), so a reported file is a recorded file.
        let journaled = if outcome == Outcome::Skipped(SkipReason::Cancelled) {
            Ok(())
        } else {
            let (after_size, after_mtime) = match outcome {
                Outcome::Replaced { .. } => match fs::metadata(&entry.path) {
                    Ok(m) => (Some(m.len()), m.modified().ok()),
                    Err(_) => (None, None),
                },
                _ => (None, None),
            };
            lock(&sh.journal).append(&Record::File {
                path: entry.path.clone(),
                outcome: outcome.clone(),
                after_size,
                after_mtime,
            })
        };

        let progress = {
            let mut st = lock(&sh.state);
            if video {
                st.active_video -= 1;
            }
            if outcome != Outcome::Skipped(SkipReason::Cancelled) {
                st.done += 1;
            }
            if let Outcome::Replaced { before, after } = outcome {
                st.saved += before.saturating_sub(after);
            }
            if matches!(&outcome, Outcome::Failed(m) if m.starts_with(DISK_FULL)) {
                sh.stop(&mut st, StopReason::DiskFull);
            }
            if let Err(e) = &journaled {
                sh.stop(&mut st, StopReason::JournalFailed(e.to_string()));
            }
            st.results[i] = Some(outcome.clone());
            sh.cv.notify_all();
            Event::Progress { done: st.done, total: sh.total, saved: st.saved }
        };
        sh.emit(Event::FileDone { path: entry.path.clone(), outcome });
        sh.emit(progress);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn temp_name_scheme_is_exact() {
        assert_eq!(temp_name_pid(".a.squeeze-tmp-12-3.jpg"), Some(12));
        assert_eq!(temp_name_pid(".a b.squeeze-video-7-0.MP4"), Some(7));
        assert_eq!(temp_name_pid("..hidden.squeeze-tmp-5-1"), Some(5));
        assert_eq!(temp_name_pid(".x.jpg.squeeze-restore-9-2.jpg"), Some(9));
        assert_eq!(temp_name_pid("..a.squeeze-tmp-1-2.squeeze-jpeg-3-4.jpg"), Some(3));
        assert_eq!(temp_name_pid(".a.squeeze-tmp-1-2."), Some(1));
        for bad in [
            "a.squeeze-tmp-1-2.jpg",
            ".squeeze-tmp-1-2.jpg",
            ".a.squeeze-foo-1-2.jpg",
            ".a.squeeze-tmp-x-2.jpg",
            ".a.squeeze-tmp-1-.jpg",
            ".a.squeeze-tmp-1.jpg",
            ".a.squeeze-tmp-1-2.jpg.bak",
            ".a.squeeze-view-1-2",
            ".a.jpg.squeeze-work",
            ".a.squeeze-tmp-1-2x.jpg",
            "photo.jpg",
            ".a.squeeze-tmp--1-2.jpg",
        ] {
            assert_eq!(temp_name_pid(bad), None, "{bad}");
        }
    }

    #[test]
    fn work_folder_names_are_recognised() {
        assert_eq!(temp_name_parts(".a.heic.squeeze-view-12-3"), Some((12, true)));
        assert_eq!(temp_name_parts("..a.squeeze-tmp-1-2.heic.squeeze-work-7-0"), Some((7, true)));
        assert_eq!(temp_name_parts(".a.squeeze-tmp-12-3.jpg"), Some((12, false)));
        for bad in [".a.squeeze-view-1-2.png", ".a.jpg.squeeze-work", ".a.squeeze-work-x-1", "a.squeeze-view-1-2"] {
            assert_eq!(temp_name_parts(bad), None, "{bad}");
        }
    }

    #[test]
    fn done_means_replaced_or_skipped_not_cancelled() {
        assert!(is_done(&Outcome::Replaced { before: 2, after: 1 }));
        assert!(is_done(&Outcome::Skipped(SkipReason::NotSmaller)));
        assert!(!is_done(&Outcome::Skipped(SkipReason::Cancelled)));
        assert!(!is_done(&Outcome::Failed("x".into())));
    }
}
