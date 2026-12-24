//! Backup zip: create, verify, restore.
//!
//! * [`backup_path`] names the zip `<parent of root>/<RootName>_backup_YYYY-MM-DD.zip`
//!   (`_2`, `_3`, ... before `.zip` when taken, so it still matches the
//!   scanner's `*_backup_*.zip` rule). A root without a name (a drive root
//!   such as `C:\` or `/`) has no parent either: the zip then goes inside the
//!   root and is named `Drive_backup_...` (Windows) or `Root_backup_...`.
//! * [`create_backup`] checks free space first, streams every file into
//!   `<zip>.<pid>.partial` (media stored, everything else Deflate level 1, zip64
//!   headers, UTF-8 names, DOS and NTFS modification times), syncs it, hashes
//!   it (SHA-256) and only then moves it to its final name without ever
//!   overwriting an existing file. On any failure the `.partial` is removed;
//!   one left by a crash is removed by the next backup next to that folder.
//!   The folder path is kept in the zip comment so [`verify_backup`] can map
//!   entry names back to the caller's files.
//! * [`verify_backup`] re-reads the whole zip and compares every entry (name,
//!   size, CRC-32 of the decompressed data) with the file on disk.
//! * [`restore`] checks the SHA-256, refuses zips with unsafe entry names
//!   (zip-slip), and extracts every entry to a hidden temp file next to its
//!   target, sets its mtime and renames it over the target. Per-file failures
//!   are collected and do not stop the run.

use crate::pipeline::TEMP_MARKER;
use crate::scan::{is_backup_zip, is_quasar_temp};
use crate::{Error, FileEntry, Result};
use chrono::{Datelike, NaiveDate, TimeZone, Timelike};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, ErrorKind, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

/// A finished, hashed backup zip.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupInfo {
    pub zip: PathBuf,
    /// Lowercase hex SHA-256 of the whole zip file.
    pub sha256: String,
}

/// Outcome of [`restore`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreReport {
    pub restored: u64,
    /// Target paths that could not be restored (each left as it was).
    pub failed: Vec<PathBuf>,
    /// The same paths as `failed`, in the same order, each with the reason.
    pub failures: Vec<(PathBuf, String)>,
}

/// Replaceable parts of [`create_backup_with`]. `BackupHooks::default()` is
/// what [`create_backup`] uses: the real free-space query and no cancel flag.
/// Tests inject `free_space` to make the space check deterministic.
pub struct BackupHooks<'a> {
    /// Free bytes available to this user on the volume holding the directory.
    pub free_space: &'a dyn Fn(&Path) -> io::Result<u64>,
    /// When set to true, the backup stops at the next chunk and is removed.
    pub cancel: Option<&'a AtomicBool>,
}

impl Default for BackupHooks<'_> {
    fn default() -> Self {
        BackupHooks { free_space: &available_space, cancel: None }
    }
}

/// Error text of a cancelled backup.
pub const CANCELLED: &str = "backup cancelled";

// Keeps the old project name so earlier backups are still recognised.
const COMMENT_PREFIX: &str = "squeeze-backup 1\nroot=";
const CHUNK: usize = 1 << 20;
/// Extensions whose content is already compressed: stored, not deflated.
const STORED_EXTS: &[&str] =
    &["jpg", "jpeg", "heic", "heif", "png", "webp", "gif", "mp4", "mov", "mkv", "webm", "avi", "m4v"];
/// 100 ns intervals between 1601-01-01 and 1970-01-01.
const FILETIME_UNIX_EPOCH: u64 = 116_444_736_000_000_000;

fn err(msg: impl Into<String>) -> Error {
    Error::Backup(msg.into())
}

fn zip_err(e: zip::result::ZipError) -> Error {
    match e {
        zip::result::ZipError::Io(e) => Error::Io(e),
        e => err(format!("backup zip error: {e}")),
    }
}

// ------------------------------------------------------------------ naming

fn fallback_name() -> &'static str {
    if cfg!(windows) {
        "Drive"
    } else {
        "Root"
    }
}

/// `root` as an absolute path without `.`/`..` (canonical when it exists).
fn absolute_root(root: &Path) -> PathBuf {
    if let Ok(p) = fs::canonicalize(root) {
        return p;
    }
    let abs = std::path::absolute(root).unwrap_or_else(|_| root.to_path_buf());
    let mut out = PathBuf::new();
    for c in abs.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    out
}

fn exists(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok()
}

/// `<zip>.<pid>.partial`: the zip while this process writes it. The pid
/// lets a later run remove the leftover of a crash ([`remove_orphan_partials`]).
fn partial_of(zip: &Path) -> PathBuf {
    let mut s = zip.as_os_str().to_owned();
    s.push(format!(".{}.partial", std::process::id()));
    PathBuf::from(s)
}

/// `(zip file name, pid)` of a `<name>_backup_<...>.zip.<pid>.partial` name.
fn partial_parts(name: &str) -> Option<(&str, u32)> {
    let (zip, pid) = name.strip_suffix(".partial")?.rsplit_once('.')?;
    if !is_backup_zip(zip) || pid.is_empty() || pid.len() > 10 || !pid.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((zip, pid.parse().ok()?))
}

/// Whether any process is writing (or crashed writing) `zip`.
fn partial_exists(zip: &Path) -> bool {
    let (Some(dir), Some(want)) = (zip.parent(), zip.file_name().and_then(|n| n.to_str())) else { return false };
    let Ok(rd) = fs::read_dir(dir) else { return false };
    rd.flatten().any(|e| e.file_name().to_str().and_then(partial_parts).is_some_and(|(z, _)| z == want))
}

/// Removes the partial backup zips in `dir` left by crashed processes
/// (regular files named `<name>_backup_<...>.zip.<pid>.partial` whose
/// process is gone; never this process's). Returns the removed paths.
pub fn remove_orphan_partials(dir: &Path) -> Vec<PathBuf> {
    let me = std::process::id();
    let mut removed = Vec::new();
    let Ok(rd) = fs::read_dir(dir) else { return removed };
    for e in rd.flatten() {
        let Some((_, pid)) = e.file_name().to_str().and_then(partial_parts) else { continue };
        if pid == me || crate::scheduler::process_alive(pid) {
            continue;
        }
        let p = e.path();
        if fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_file()) && fs::remove_file(&p).is_ok() {
            removed.push(p);
        }
    }
    removed
}

/// `<parent of root>/<RootName>_backup_YYYY-MM-DD.zip`, or with `_2`, `_3`,
/// ... before `.zip` when that name (or a `.partial` of it) already exists.
/// See the module docs for roots without a name.
pub fn backup_path(root: &Path, today: NaiveDate) -> PathBuf {
    let root = absolute_root(root);
    let (dir, name) = match (root.parent(), root.file_name()) {
        (Some(p), Some(n)) => (p.to_path_buf(), n.to_string_lossy().into_owned()),
        _ => (root.clone(), fallback_name().to_string()),
    };
    let date = format!("{:04}-{:02}-{:02}", today.year(), today.month(), today.day());
    let mut i = 1u32;
    loop {
        let file = if i == 1 { format!("{name}_backup_{date}.zip") } else { format!("{name}_backup_{date}_{i}.zip") };
        let p = dir.join(file);
        if !exists(&p) && !partial_exists(&p) {
            return p;
        }
        i += 1;
    }
}

// ------------------------------------------------------------------ free space

/// Bytes a backup of `total` bytes of files needs: media barely compresses,
/// so the full size plus 5 % plus 16 MiB for headers and slack.
pub fn required_space(total: u64) -> u64 {
    total.saturating_add(total / 20).saturating_add(16 * 1024 * 1024)
}

/// Free bytes available to the current user on the volume holding `dir`.
#[cfg(unix)]
pub fn available_space(dir: &Path) -> io::Result<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(dir.as_os_str().as_bytes()).map_err(|e| io::Error::new(ErrorKind::InvalidInput, e))?;
    // SAFETY: `c` is a valid NUL-terminated string and `s` a valid out pointer.
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
        return Err(io::Error::last_os_error());
    }
    #[allow(clippy::unnecessary_cast, clippy::useless_conversion)]
    Ok((s.f_bavail as u64).saturating_mul(s.f_frsize as u64))
}

/// Free bytes available to the current user on the volume holding `dir`.
#[cfg(windows)]
pub fn available_space(dir: &Path) -> io::Result<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let w: Vec<u16> = dir.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut avail: u64 = 0;
    // SAFETY: `w` is NUL-terminated; null pointers are allowed for the totals.
    let ok = unsafe { GetDiskFreeSpaceExW(w.as_ptr(), &mut avail, std::ptr::null_mut(), std::ptr::null_mut()) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(avail)
}

// ------------------------------------------------------------------ entry names

/// Whether one `/`-separated component of an entry name is safe to create
/// on every supported platform (no traversal, no drive or stream syntax).
fn safe_component(c: &str) -> bool {
    if c.is_empty() || c == "." || c == ".." {
        return false;
    }
    // Windows strips trailing dots and spaces: ".. " would mean "..".
    if c.trim_end_matches(['.', ' ']).is_empty() {
        return false;
    }
    if c.chars().any(|ch| ch == '\\' || ch == ':' || ch == '/' || (ch as u32) < 0x20) {
        return false;
    }
    if cfg!(windows) {
        if c.chars().any(|ch| matches!(ch, '<' | '>' | '"' | '|' | '?' | '*')) || c.ends_with(['.', ' ']) {
            return false;
        }
        let base = c.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
        let reserved = matches!(base.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
            || (base.len() == 4
                && (base.starts_with("COM") || base.starts_with("LPT"))
                && base.as_bytes()[3].is_ascii_digit());
        if reserved {
            return false;
        }
    }
    true
}

/// Splits an entry name into safe components, or `None` when the name could
/// escape the destination (absolute, `..`, drive prefix, backslashes, ...).
fn safe_components(name: &str) -> Option<Vec<&str>> {
    if name.is_empty() || name.starts_with('/') {
        return None;
    }
    let parts: Vec<&str> = name.split('/').collect();
    parts.iter().all(|c| safe_component(c)).then_some(parts)
}

/// Possible spellings of the root a scan may have used for its paths.
fn root_forms(root: &Path) -> Vec<PathBuf> {
    let mut v = vec![root.to_path_buf()];
    for p in [std::path::absolute(root).ok(), fs::canonicalize(root).ok()].into_iter().flatten() {
        if !v.contains(&p) {
            v.push(p);
        }
    }
    v
}

/// The `/`-joined, root-relative entry name of `path`.
fn entry_name(forms: &[PathBuf], path: &Path) -> Result<String> {
    let rel = forms.iter().find_map(|r| path.strip_prefix(r).ok().map(Path::to_path_buf)).or_else(|| {
        let parent = fs::canonicalize(path.parent()?).ok()?;
        let full = parent.join(path.file_name()?);
        forms.iter().find_map(|r| full.strip_prefix(r).ok().map(Path::to_path_buf))
    });
    let Some(rel) = rel else {
        return Err(err(format!("{} is not inside the folder being backed up", path.display())));
    };
    let mut parts = Vec::new();
    for c in rel.components() {
        match c {
            Component::Normal(s) => match s.to_str() {
                Some(s) => parts.push(s),
                None => return Err(err(format!("{}: the name is not valid Unicode", path.display()))),
            },
            _ => return Err(err(format!("{}: unexpected path component", path.display()))),
        }
    }
    let name = parts.join("/");
    if parts.is_empty() || safe_components(&name).is_none() {
        return Err(err(format!("{}: this name cannot be stored safely in a backup", path.display())));
    }
    Ok(name)
}

struct Item<'a> {
    entry: &'a FileEntry,
    name: String,
}

/// The files a backup holds: `files` minus temp files, backup zips
/// (including the zip being written) and duplicates; sorted by entry name.
fn select<'a>(root: &Path, files: &'a [FileEntry], zip: &Path) -> Result<Vec<Item<'a>>> {
    let forms = root_forms(root);
    let partial = partial_of(zip);
    let mut out: BTreeMap<String, Item<'a>> = BTreeMap::new();
    for e in files {
        let file_name = e.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if is_quasar_temp(&file_name) || is_backup_zip(&file_name) || e.path == zip || e.path == partial {
            continue;
        }
        let name = entry_name(&forms, &e.path)?;
        out.entry(name.clone()).or_insert(Item { entry: e, name });
    }
    Ok(out.into_values().collect())
}

// ------------------------------------------------------------------ times

fn to_filetime(t: SystemTime) -> u64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => FILETIME_UNIX_EPOCH
            .saturating_add(d.as_secs().saturating_mul(10_000_000))
            .saturating_add(u64::from(d.subsec_nanos() / 100)),
        Err(e) => {
            let d = e.duration();
            FILETIME_UNIX_EPOCH
                .saturating_sub(d.as_secs().saturating_mul(10_000_000))
                .saturating_sub(u64::from(d.subsec_nanos()).div_ceil(100))
        }
    }
}

fn from_filetime(ft: u64) -> SystemTime {
    if ft >= FILETIME_UNIX_EPOCH {
        let d = ft - FILETIME_UNIX_EPOCH;
        UNIX_EPOCH + Duration::new(d / 10_000_000, ((d % 10_000_000) * 100) as u32)
    } else {
        let d = FILETIME_UNIX_EPOCH - ft;
        UNIX_EPOCH - Duration::new(d / 10_000_000, ((d % 10_000_000) * 100) as u32)
    }
}

/// Local-time DOS timestamp (what most unzip tools show); 1980-01-01 when
/// out of the DOS range.
fn dos_time(t: SystemTime) -> zip::DateTime {
    let dt: chrono::DateTime<chrono::Local> = t.into();
    let conv = || -> Option<zip::DateTime> {
        zip::DateTime::from_date_and_time(
            u16::try_from(dt.year()).ok()?,
            dt.month() as u8,
            dt.day() as u8,
            dt.hour() as u8,
            dt.minute() as u8,
            dt.second().min(59) as u8,
        )
        .ok()
    };
    conv().unwrap_or_default()
}

fn from_dos_time(d: zip::DateTime) -> Option<SystemTime> {
    let dt = chrono::Local
        .with_ymd_and_hms(
            i32::from(d.year()),
            u32::from(d.month()),
            u32::from(d.day()),
            u32::from(d.hour()),
            u32::from(d.minute()),
            u32::from(d.second()),
        )
        .earliest()?;
    Some(dt.into())
}

/// The entry's modification time and whether it is precise (NTFS field,
/// 100 ns) rather than a DOS time (2 s, local time).
fn entry_time<R: Read>(f: &zip::read::ZipFile<'_, R>) -> Option<(SystemTime, bool)> {
    for x in f.extra_data_fields() {
        if let zip::extra_fields::ExtraField::Ntfs(n) = x {
            if n.mtime() != 0 {
                return Some((from_filetime(n.mtime()), true));
            }
        }
    }
    f.last_modified().and_then(from_dos_time).map(|t| (t, false))
}

/// Whether a file's current mtime already equals the recorded one, as far as
/// the zip and the file system can tell:
/// * NTFS field (precise): equal after truncating both to 100 ns. If the
///   file's time has no sub-second part (a file system with 1 s or 2 s
///   resolution such as FAT/HFS+), a difference under 2 s also counts as
///   equal, since such a file system cannot store anything closer.
/// * DOS time only: equal when less than 2 s apart (DOS resolution).
fn same_mtime(current: SystemTime, recorded: SystemTime, precise: bool) -> bool {
    let diff = current.duration_since(recorded).unwrap_or_else(|e| e.duration());
    let coarse = diff < Duration::from_secs(2);
    if !precise {
        return coarse;
    }
    let (c, r) = (to_filetime(current), to_filetime(recorded));
    c == r || (coarse && current.duration_since(UNIX_EPOCH).is_ok_and(|d| d.subsec_nanos() == 0))
}

/// Sets only the mtime of an existing file whose content is already right.
/// Windows: through a handle opened with just FILE_WRITE_ATTRIBUTES, with the
/// read-only attribute cleared for the call and re-applied afterwards.
/// Unix: by path (`utimensat`), which the owner may do even on a read-only
/// mode, so the mode is never touched.
fn set_mtime_in_place(target: &Path, t: SystemTime, read_only: Option<&fs::Permissions>) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
        if read_only.is_some() {
            clear_read_only(target).map_err(|e| ctx("cannot clear the read-only attribute", e))?;
        }
        let res = OpenOptions::new()
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .open(target)
            .and_then(|h| h.set_modified(t))
            .map_err(|e| ctx("cannot set the modification time", e));
        if let Some(p) = read_only {
            let again = reapply_read_only(target, p).map_err(|e| ctx("could not make it read-only again", e));
            res?;
            return again;
        }
        res
    }
    #[cfg(not(windows))]
    {
        let _ = read_only;
        filetime::set_file_mtime(target, filetime::FileTime::from_system_time(t))
            .map_err(|e| ctx("cannot set the modification time", e))
    }
}

// ------------------------------------------------------------------ helpers

/// Lowercase hex SHA-256 of a file, streamed.
pub fn sha256_file(path: &Path) -> Result<String> {
    let mut f = File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; CHUNK];
    loop {
        let n = match f.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        };
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// Streams `r` to the end, returning (bytes, CRC-32).
fn crc_of(mut r: impl Read, mut on_chunk: impl FnMut(&[u8]) -> io::Result<()>) -> io::Result<(u64, u32)> {
    let mut h = crc32fast::Hasher::new();
    let mut n_total = 0u64;
    let mut buf = vec![0u8; CHUNK];
    loop {
        let n = match r.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        h.update(&buf[..n]);
        n_total += n as u64;
        on_chunk(&buf[..n])?;
    }
    Ok((n_total, h.finalize()))
}

/// Makes a rename in `p`'s directory durable (Unix); best effort.
fn sync_parent(p: &Path) {
    #[cfg(unix)]
    if let Some(d) = p.parent().and_then(|d| File::open(d).ok()) {
        let _ = d.sync_all();
    }
    #[cfg(not(unix))]
    let _ = p;
}

/// Removes the file on drop unless disarmed.
struct Cleanup {
    path: PathBuf,
    armed: bool,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn check_unchanged(e: &FileEntry) -> Result<()> {
    let m = match fs::symlink_metadata(&e.path) {
        Ok(m) => m,
        Err(x) if x.kind() == ErrorKind::NotFound => {
            return Err(err(format!("{} no longer exists; scan the folder again", e.path.display())))
        }
        Err(x) => return Err(err(format!("cannot read {}: {x}", e.path.display()))),
    };
    if !m.is_file() || m.len() != e.size || m.modified().ok() != Some(e.mtime) {
        return Err(err(format!("{} changed since the scan; scan the folder again", e.path.display())));
    }
    Ok(())
}

// ------------------------------------------------------------------ create

/// Creates the backup zip next to `root` holding `files` (see module docs).
/// `progress(done_bytes, total_bytes)` is called as data is written.
pub fn create_backup(root: &Path, files: &[FileEntry], progress: impl Fn(u64, u64)) -> Result<BackupInfo> {
    create_backup_with(root, files, progress, &BackupHooks::default())
}

/// [`create_backup`] with an injectable free-space query and a cancel flag.
pub fn create_backup_with(
    root: &Path,
    files: &[FileEntry],
    progress: impl Fn(u64, u64),
    hooks: &BackupHooks<'_>,
) -> Result<BackupInfo> {
    let root_abs = absolute_root(root);
    let Some(root_str) = root_abs.to_str() else {
        return Err(err(format!("{}: the folder path is not valid Unicode", root_abs.display())));
    };
    // A crash while writing an earlier backup left its `.partial` (possibly
    // many GB) next to the folder: remove it before the space check.
    if let Some(parent) = root_abs.parent() {
        remove_orphan_partials(parent);
    }
    let zip = backup_path(&root_abs, chrono::Local::now().date_naive());
    let dir = zip.parent().map(Path::to_path_buf).unwrap_or_default();
    let items = select(root, files, &zip)?;

    for it in &items {
        check_unchanged(it.entry)?;
    }
    let total: u64 = items.iter().map(|i| i.entry.size).sum();
    let need = required_space(total);
    let free = (hooks.free_space)(&dir)
        .map_err(|e| err(format!("cannot check free space in {}: {e}", dir.display())))?;
    if free < need {
        return Err(err(format!(
            "not enough free space for the backup in {}: {} MiB needed, {} MiB available",
            dir.display(),
            need.div_ceil(1 << 20),
            free >> 20
        )));
    }

    let partial = partial_of(&zip);
    let file = OpenOptions::new().write(true).create_new(true).open(&partial)?;
    let guard = Cleanup { path: partial.clone(), armed: true };

    let mut w = ZipWriter::new(BufWriter::with_capacity(CHUNK, file));
    w.set_comment(format!("{COMMENT_PREFIX}{root_str}")).map_err(zip_err)?;
    let cancelled = || hooks.cancel.is_some_and(|c| c.load(Ordering::SeqCst));
    let mut done = 0u64;
    progress(0, total);
    for it in &items {
        let e = it.entry;
        if cancelled() {
            return Err(err(CANCELLED));
        }
        let mut src = File::open(&e.path).map_err(|x| err(format!("cannot read {}: {x}", e.path.display())))?;
        let meta = src.metadata()?;
        let store = STORED_EXTS.contains(&e.ext.to_ascii_lowercase().as_str())
            || e.path.extension().is_some_and(|x| STORED_EXTS.contains(&x.to_string_lossy().to_ascii_lowercase().as_str()));
        let base = if store {
            SimpleFileOptions::default().compression_method(CompressionMethod::Stored)
        } else {
            SimpleFileOptions::default().compression_method(CompressionMethod::Deflated).compression_level(Some(1))
        };
        let ft = to_filetime(e.mtime);
        let at = meta.accessed().map(to_filetime).unwrap_or(ft);
        let ct = meta.created().map(to_filetime).unwrap_or(ft);
        let opts = base
            .large_file(true)
            .last_modified_time(dos_time(e.mtime))
            .with_ntfs_times(ft, at, ct)
            .map_err(zip_err)?;
        w.start_file(it.name.as_str(), opts).map_err(zip_err)?;
        let mut n = 0u64;
        let mut buf = vec![0u8; CHUNK];
        loop {
            let k = match src.read(&mut buf) {
                Ok(0) => break,
                Ok(k) => k,
                Err(x) if x.kind() == ErrorKind::Interrupted => continue,
                Err(x) => return Err(err(format!("cannot read {}: {x}", e.path.display()))),
            };
            w.write_all(&buf[..k])?;
            n += k as u64;
            if n > e.size {
                return Err(err(format!("{} changed since the scan; scan the folder again", e.path.display())));
            }
            done += k as u64;
            progress(done, total);
            if cancelled() {
                return Err(err(CANCELLED));
            }
        }
        drop(src);
        if n != e.size {
            return Err(err(format!("{} changed since the scan; scan the folder again", e.path.display())));
        }
        check_unchanged(e)?;
        if e.size == 0 {
            progress(done, total);
        }
    }
    let file = w.finish().map_err(zip_err)?.into_inner().map_err(|e| Error::Io(e.into_error()))?;
    file.sync_all()?;
    drop(file);
    if cancelled() {
        return Err(err(CANCELLED));
    }
    let sha256 = sha256_file(&partial)?;

    // Final name: never overwrite a zip that appeared meanwhile.
    match fs::hard_link(&partial, &zip) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {
            return Err(err(format!("{} appeared while the backup was written", zip.display())))
        }
        Err(_) => {
            // No hard links on this volume (FAT/exFAT): check, then rename.
            if exists(&zip) {
                return Err(err(format!("{} appeared while the backup was written", zip.display())));
            }
            fs::rename(&partial, &zip)?;
        }
    }
    drop(guard); // removes the `.partial` hard link, if any
    sync_parent(&zip);
    Ok(BackupInfo { zip, sha256 })
}

// ------------------------------------------------------------------ verify

fn check_sha(info: &BackupInfo) -> Result<()> {
    let actual = sha256_file(&info.zip)
        .map_err(|e| err(format!("cannot read the backup {}: {e}", info.zip.display())))?;
    if !actual.eq_ignore_ascii_case(info.sha256.trim()) {
        return Err(err(format!("the backup {} is damaged (checksum mismatch)", info.zip.display())));
    }
    Ok(())
}

fn open_archive(zip: &Path) -> Result<ZipArchive<std::io::BufReader<File>>> {
    let a = ZipArchive::new(std::io::BufReader::with_capacity(CHUNK, File::open(zip)?)).map_err(zip_err)?;
    if a.has_duplicate_names() {
        return Err(err(format!("the backup {} has duplicate entries", zip.display())));
    }
    Ok(a)
}

/// The folder the backup was made of, from the zip comment.
fn recorded_root<R: Read + std::io::Seek>(a: &ZipArchive<R>, zip: &Path) -> Result<PathBuf> {
    std::str::from_utf8(a.comment())
        .ok()
        .and_then(|c| c.strip_prefix(COMMENT_PREFIX))
        .map(PathBuf::from)
        .ok_or_else(|| err(format!("{} is not a backup made by this app", zip.display())))
}

/// `p` canonicalized; when it does not exist (yet), its nearest existing
/// ancestor canonicalized plus the remaining components.
fn resolve(p: &Path) -> PathBuf {
    if let Ok(c) = fs::canonicalize(p) {
        return c;
    }
    let abs = absolute_root(p);
    match (abs.parent(), abs.file_name()) {
        (Some(parent), Some(name)) => resolve(parent).join(name),
        _ => abs,
    }
}

/// Whether two spellings name the same folder (case-insensitive on Windows).
fn same_folder(a: &Path, b: &Path) -> bool {
    let (a, b) = (resolve(a), resolve(b));
    if cfg!(windows) {
        a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
    } else {
        a == b
    }
}

/// Re-reads the whole zip and checks that it holds exactly `files` (minus
/// what [`create_backup`] skips): its SHA-256 must match, and for every file
/// the entry's size and the CRC-32 of its decompressed data must equal the
/// file on disk (streamed and checksummed again, not taken from the zip's
/// directory). Missing, extra and mismatched entries are errors.
pub fn verify_backup(info: &BackupInfo, files: &[FileEntry]) -> Result<()> {
    verify_entries(info, files, true)
}

/// Like [`verify_backup`], but the zip may also hold files not in `files`:
/// every file in `files` must have a matching, intact entry. Used when a
/// run is resumed and part of the backed-up files was already replaced.
pub fn verify_backup_covers(info: &BackupInfo, files: &[FileEntry]) -> Result<()> {
    verify_entries(info, files, false)
}

fn verify_entries(info: &BackupInfo, files: &[FileEntry], exact: bool) -> Result<()> {
    check_sha(info)?;
    let mut a = open_archive(&info.zip)?;
    let root = recorded_root(&a, &info.zip)?;
    let items = select(&root, files, &info.zip)?;
    let mut expected: BTreeMap<&str, &FileEntry> = items.iter().map(|i| (i.name.as_str(), i.entry)).collect();

    for idx in 0..a.len() {
        let mut f = a.by_index(idx).map_err(zip_err)?;
        let name = f.name().map_err(zip_err)?.into_owned();
        let Some(e) = expected.remove(name.as_str()) else {
            if !exact {
                continue;
            }
            return Err(err(format!("the backup holds an unexpected entry: {name}")));
        };
        if !f.is_file() || f.encrypted() {
            return Err(err(format!("the backup entry {name} is not a plain file")));
        }
        let (zsize, zcrc) = (f.size(), f.crc32());
        let (rn, rcrc) =
            crc_of(&mut f, |_| Ok(())).map_err(|x| err(format!("the backup entry {name} is damaged: {x}")))?;
        drop(f);
        let disk = File::open(&e.path).map_err(|x| err(format!("cannot read {}: {x}", e.path.display())))?;
        let (dn, dcrc) = crc_of(disk, |_| Ok(())).map_err(|x| err(format!("cannot read {}: {x}", e.path.display())))?;
        if rn != zsize || rcrc != zcrc || rn != dn || rcrc != dcrc || dn != e.size {
            return Err(err(format!("the backup copy of {} does not match the file", e.path.display())));
        }
    }
    if let Some((name, e)) = expected.into_iter().next() {
        return Err(err(format!("{} ({name}) is missing from the backup", e.path.display())));
    }
    Ok(())
}

// ------------------------------------------------------------------ restore

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// `.stem.squeeze-restore-<pid>-<n>.ext`, hidden and recognised as a temp
/// file by the scanner.
fn restore_temp_name(name: &str) -> String {
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s, format!(".{e}")),
        _ => (name, String::new()),
    };
    let stem: String = stem.chars().take(60).collect();
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!(".{stem}{TEMP_MARKER}restore-{}-{n}{ext}", std::process::id())
}

/// The scanner's rule ([`crate::links::entry_link`]): symbolic links and
/// junctions are links; cloud placeholders and other reparse points are
/// ordinary files and folders, so restore writes into the same folders the
/// scan walked. A tag that cannot be read counts as a link (refused).
fn is_link(path: &Path, m: &fs::Metadata) -> bool {
    !matches!(crate::links::entry_link(path, m), Ok(None))
}

fn ctx(msg: &str, e: io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("{msg}: {e}"))
}

/// Lets an atomic replace go over a read-only target. Only Windows refuses to
/// replace a read-only file; on Unix the directory's permissions decide and
/// the target's mode is left alone.
fn clear_read_only(target: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        let mut p = fs::metadata(target)?.permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        p.set_readonly(false);
        fs::set_permissions(target, p)?;
    }
    #[cfg(not(windows))]
    let _ = target;
    Ok(())
}

/// Makes `target` read-only again like the file it replaced (`orig`).
fn reapply_read_only(target: &Path, orig: &fs::Permissions) -> io::Result<()> {
    #[cfg(windows)]
    {
        let _ = orig;
        let mut p = fs::metadata(target)?.permissions();
        p.set_readonly(true);
        fs::set_permissions(target, p)
    }
    #[cfg(not(windows))]
    fs::set_permissions(target, orig.clone())
}

/// Creates (or checks) each directory of `parts[..len-1]` under `root`,
/// refusing to go through anything that is not a real directory.
fn prepare_dirs(root: &Path, parts: &[&str]) -> io::Result<PathBuf> {
    let mut cur = root.to_path_buf();
    for c in &parts[..parts.len() - 1] {
        cur.push(c);
        match fs::symlink_metadata(&cur) {
            Ok(m) if is_link(&cur, &m) => return Err(io::Error::other("path goes through a link")),
            Ok(m) if m.is_dir() => {}
            Ok(_) => return Err(io::Error::other("a file is in the way of a folder")),
            Err(e) if e.kind() == ErrorKind::NotFound => {
                match fs::create_dir(&cur) {
                    Ok(()) => {}
                    Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(e),
                }
                let m = fs::symlink_metadata(&cur)?;
                if is_link(&cur, &m) || !m.is_dir() {
                    return Err(io::Error::other("path goes through a link"));
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(cur)
}

fn restore_one<R: Read + std::io::Seek>(
    a: &mut ZipArchive<R>,
    idx: usize,
    root: &Path,
    parts: &[&str],
    done: &mut u64,
    total: u64,
    progress: &impl Fn(u64, u64),
) -> io::Result<()> {
    let dir = prepare_dirs(root, parts)?;
    let file_name = parts[parts.len() - 1];
    let target = dir.join(file_name);
    let existing = match fs::symlink_metadata(&target) {
        Ok(m) if is_link(&target, &m) || !m.is_file() => return Err(io::Error::other("target is not a regular file")),
        Ok(m) => Some(m),
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(e) => return Err(ctx("cannot read the current file", e)),
    };
    let mut f = a.by_index(idx).map_err(|e| io::Error::other(format!("cannot read the backup entry: {e}")))?;
    let (want_size, want_crc) = (f.size(), f.crc32());
    let time = entry_time(&f);
    let mtime = time.map(|(t, _)| t);

    // Already identical content (size + streamed CRC-32): no rewrite. Only a
    // wrong mtime is corrected in place; a file whose mtime is right too is
    // not opened for writing at all.
    if let Some(m) = &existing {
        if m.len() == want_size {
            let same = File::open(&target)
                .and_then(|t| crc_of(t, |_| Ok(())))
                .is_ok_and(|(n, c)| n == want_size && c == want_crc);
            if same {
                drop(f);
                if let (Some((t, precise)), Ok(cur)) = (time, m.modified()) {
                    if !same_mtime(cur, t, precise) {
                        let ro = Some(m.permissions()).filter(|p| p.readonly());
                        set_mtime_in_place(&target, t, ro.as_ref())?;
                    }
                }
                *done += want_size;
                progress(*done, total);
                return Ok(());
            }
        }
    }
    let read_only = existing.as_ref().map(|m| m.permissions()).filter(|p| p.readonly());

    let mut tmp = None;
    for _ in 0..64 {
        let p = dir.join(restore_temp_name(file_name));
        match OpenOptions::new().write(true).create_new(true).open(&p) {
            Ok(file) => {
                tmp = Some((file, Cleanup { path: p, armed: true }));
                break;
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(ctx("cannot create a temp file", e)),
        }
    }
    let Some((out, guard)) = tmp else { return Err(io::Error::other("no free temp file name")) };
    let mut out = BufWriter::with_capacity(CHUNK, out);
    let (n, crc) = crc_of(&mut f, |chunk| {
        out.write_all(chunk)?;
        *done += chunk.len() as u64;
        progress(*done, total);
        Ok(())
    })
    .map_err(|e| ctx("cannot extract the file", e))?;
    drop(f);
    if n != want_size || crc != want_crc {
        return Err(io::Error::other("backup entry is damaged"));
    }
    let out = out.into_inner().map_err(|e| ctx("cannot write the file", e.into_error()))?;
    if let Some(t) = mtime {
        out.set_modified(t).map_err(|e| ctx("cannot set the modification time", e))?;
    }
    out.sync_all().map_err(|e| ctx("cannot write the file", e))?;
    drop(out);
    if read_only.is_some() {
        clear_read_only(&target).map_err(|e| ctx("cannot clear the read-only attribute", e))?;
    }
    // Atomic replace; the old file is never deleted first.
    if let Err(e) = fs::rename(&guard.path, &target) {
        if let Some(p) = &read_only {
            let _ = reapply_read_only(&target, p);
        }
        return Err(ctx("cannot replace the current file", e));
    }
    let mut guard = guard;
    guard.armed = false;
    sync_parent(&target);
    if let Some(p) = &read_only {
        reapply_read_only(&target, p).map_err(|e| ctx("restored, but could not make it read-only again", e))?;
    }
    Ok(())
}

/// Puts every file of the backup back under `root` with its content and
/// mtime. Guarantees:
/// * Refuses (Err, nothing written or created) when the zip's SHA-256 does
///   not match, `root` is not the folder recorded in the zip comment (both
///   canonicalized; a missing folder is resolved through its nearest
///   existing parent; case-insensitive on Windows), or any entry name is
///   unsafe.
/// * Every file counted in `restored` ends with the entry's exact bytes and
///   its recorded mtime (100 ns precision; see `same_mtime` for coarse file
///   systems and DOS-only entries).
///   - Content differs or file missing: extracted to a temp file, CRC
///     checked, mtime set, atomically renamed over the target. A read-only
///     target is made writable for the swap (Windows) and read-only again
///     afterwards.
///   - Content identical (size and CRC-32): not rewritten; a wrong mtime is
///     set in place (read-only kept), a right one is left alone.
/// * Any per-file failure leaves that file's content as it was, is listed in
///   [`RestoreReport::failed`] and [`RestoreReport::failures`] (with the
///   reason), and the run continues. Files not in the zip are never touched.
/// * `progress(done_bytes, total_bytes)` reaches the total.
pub fn restore(info: &BackupInfo, root: &Path, progress: impl Fn(u64, u64)) -> Result<RestoreReport> {
    check_sha(info)?;
    let mut a = open_archive(&info.zip)?;
    let recorded = recorded_root(&a, &info.zip)?;
    if !same_folder(&recorded, root) {
        return Err(err(format!(
            "this backup was made of {}, not {}; nothing was restored",
            recorded.display(),
            root.display()
        )));
    }
    let mut plan: Vec<(usize, String)> = Vec::new();
    let mut total = 0u64;
    for idx in 0..a.len() {
        let f = a.by_index_raw(idx).map_err(zip_err)?;
        let name = f.name().map_err(zip_err)?.into_owned();
        if f.encrypted() || f.is_symlink() {
            return Err(err(format!("the backup entry {name:?} is not a plain file")));
        }
        if f.is_dir() {
            let trimmed = name.trim_end_matches('/');
            if !trimmed.is_empty() && safe_components(trimmed).is_none() {
                return Err(err(format!("the backup holds an unsafe entry name: {name:?}")));
            }
            continue;
        }
        if safe_components(&name).is_none() {
            return Err(err(format!("the backup holds an unsafe entry name: {name:?}")));
        }
        total += f.size();
        plan.push((idx, name));
    }

    fs::create_dir_all(root)?;
    let mut report = RestoreReport::default();
    let mut done = 0u64;
    progress(0, total);
    for (idx, name) in plan {
        let parts = safe_components(&name).expect("checked above");
        let before = done;
        match restore_one(&mut a, idx, root, &parts, &mut done, total, &progress) {
            Ok(()) => report.restored += 1,
            Err(e) => {
                let path = parts.iter().fold(root.to_path_buf(), |p, c| p.join(c));
                report.failed.push(path.clone());
                report.failures.push((path, e.to_string()));
                // Count the entry as processed so progress still reaches the total.
                let size = a.by_index_raw(idx).map(|f| f.size()).unwrap_or(0);
                done = before + size;
                progress(done, total);
            }
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drive_root_uses_fallback_name_inside_root() {
        let d = NaiveDate::from_ymd_opt(2026, 1, 2).unwrap();
        #[cfg(unix)]
        assert_eq!(backup_path(Path::new("/"), d), Path::new("/Root_backup_2026-01-02.zip"));
        #[cfg(windows)]
        {
            let p = backup_path(Path::new(r"C:\"), d);
            assert!(p.ends_with("Drive_backup_2026-01-02.zip"), "{p:?}");
        }
    }

    #[test]
    fn same_folder_resolves_missing_and_dotted_paths() {
        let t = tempfile::tempdir().unwrap();
        let r = t.path().join("Trip");
        assert!(same_folder(&r, &t.path().join("x/../Trip/.")));
        assert!(!same_folder(&r, &t.path().join("Other")));
        fs::create_dir(&r).unwrap();
        assert!(same_folder(&r, &t.path().join("Trip")));
    }

    #[test]
    fn mtime_comparison_rules() {
        let t = UNIX_EPOCH + Duration::new(1_600_000_000, 123_456_700);
        assert!(same_mtime(t, t, true));
        assert!(same_mtime(t + Duration::from_nanos(99), t, true), "below 100 ns is not storable");
        assert!(!same_mtime(t + Duration::from_nanos(100), t, true));
        assert!(!same_mtime(t + Duration::from_secs(1), t, true));
        // A 1 s / 2 s file system stores whole seconds only.
        assert!(same_mtime(UNIX_EPOCH + Duration::from_secs(1_600_000_000), t, true));
        assert!(!same_mtime(UNIX_EPOCH + Duration::from_secs(1_600_000_003), t, true));
        // DOS time only: 2 s resolution.
        assert!(same_mtime(t + Duration::from_millis(1900), t, false));
        assert!(!same_mtime(t + Duration::from_secs(2), t, false));
    }

    #[test]
    fn filetime_roundtrip() {
        for t in [
            UNIX_EPOCH,
            UNIX_EPOCH + Duration::new(1_600_000_000, 123_456_700),
            UNIX_EPOCH - Duration::new(86_400 * 365, 500),
        ] {
            assert_eq!(from_filetime(to_filetime(t)), t);
        }
    }

    #[test]
    fn component_rules() {
        for ok in ["a.jpg", "-dash.png", "a b", "日本.jpg", ".hidden", "a..b"] {
            assert!(safe_component(ok), "{ok}");
        }
        for bad in ["", ".", "..", "...", ".. ", "a\\b", "c:", "x\u{1}", "a/b"] {
            assert!(!safe_component(bad), "{bad:?}");
        }
        assert!(safe_components("a/b/c.jpg").is_some());
        assert!(safe_components("/a").is_none());
        assert!(safe_components("a//b").is_none());
    }

    #[test]
    fn dos_time_roundtrip_to_the_second_pair() {
        let t = UNIX_EPOCH + Duration::from_secs(1_600_000_000);
        let back = from_dos_time(dos_time(t)).unwrap();
        let diff = t.duration_since(back).unwrap_or_else(|e| e.duration());
        assert!(diff <= Duration::from_secs(2), "{diff:?}");
        // Before 1980: clamped, no panic.
        let _ = dos_time(UNIX_EPOCH);
    }
}
