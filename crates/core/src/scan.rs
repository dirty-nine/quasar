//! Directory walk, classification and grouping.

use crate::{FileEntry, FileKind, GroupId, Result};
use std::sync::atomic::{AtomicBool, Ordering};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

const IMAGE_EXTS: &[&str] = &["jpg", "jpeg", "png", "heic", "heif", "webp", "gif", "bmp", "tif", "tiff"];
const VIDEO_EXTS: &[&str] = &["mp4", "mov", "mkv", "avi", "webm"];
const RAW_EXTS: &[&str] = &[
    "cr2", "cr3", "crw", "nef", "nrw", "arw", "sr2", "srf", "dng", "raf", "orf", "rw2", "pef", "srw", "x3f", "3fr",
    "erf", "kdc", "mrw", "mef", "mos", "raw",
];
const SIDECAR_EXTS: &[&str] = &["xmp", "aae"];

/// Collapse extension spellings of the same format.
fn canon(ext: &str) -> &str {
    match ext {
        "jpeg" | "jpg" | "jpe" => "jpg",
        "tif" | "tiff" => "tiff",
        "heif" | "heic" => "heic",
        "mp4" | "mov" | "m4v" => "mp4",
        e => e,
    }
}

/// Matches the spec's `*_backup_*.zip`: any name containing `_backup_` followed
/// by at least one character before the `.zip` extension.
pub fn is_backup_zip(name: &str) -> bool {
    let lower = name.to_lowercase();
    let Some(stem) = lower.strip_suffix(".zip") else { return false };
    match stem.rfind("_backup_") {
        Some(i) => stem.len() > i + "_backup_".len(),
        None => false,
    }
}

/// A temp file or work folder left behind by the pipeline, an adapter or a
/// restore (`.name.squeeze-...`, see [`crate::pipeline::TEMP_MARKER`]). Such
/// leftovers are reported as [`FileKind::Other`] and never compressed or
/// backed up; leftover work folders are not walked into.
pub fn is_squeeze_temp(name: &str) -> bool {
    name.starts_with('.') && name[1..].contains(crate::pipeline::TEMP_MARKER)
}

fn magic_ext(path: &Path) -> Option<(FileKind, String)> {
    let mut buf = vec![0u8; 8192];
    let n = File::open(path).ok()?.read(&mut buf).ok()?;
    let t = infer::get(&buf[..n])?;
    let kind = match t.matcher_type() {
        infer::MatcherType::Image => FileKind::Image,
        infer::MatcherType::Video => FileKind::Video,
        _ => return None,
    };
    Some((kind, t.extension().to_string()))
}

fn classify(path: &Path, ext: &str, read_content: bool) -> (FileKind, String) {
    if RAW_EXTS.contains(&ext) {
        return (FileKind::Raw, ext.to_string());
    }
    if SIDECAR_EXTS.contains(&ext) {
        return (FileKind::Sidecar, ext.to_string());
    }
    let by_ext = if IMAGE_EXTS.contains(&ext) {
        Some(FileKind::Image)
    } else if VIDEO_EXTS.contains(&ext) {
        Some(FileKind::Video)
    } else {
        None
    };
    match (by_ext, if read_content { magic_ext(path) } else { None }) {
        (Some(k), Some((mk, me))) if k == mk => {
            if canon(&me) == canon(ext) || (k == FileKind::Video && canon(&me) == "mp4" && canon(ext) == "mp4") {
                (k, ext.to_string())
            } else {
                (k, me)
            }
        }
        (Some(_), Some((mk, me))) => (mk, me),
        (Some(k), None) => (k, ext.to_string()),
        (None, Some((mk, me))) => (mk, me),
        (None, None) => (FileKind::Other, ext.to_string()),
    }
}

#[cfg(windows)]
fn extend(root: &Path) -> PathBuf {
    std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())
}
#[cfg(not(windows))]
fn extend(root: &Path) -> PathBuf {
    root.to_path_buf()
}

/// Walk `root` (never following symlinks or junctions), classify files and
/// group Live Photo pairs, RAW+JPEG pairs and sidecars.
pub fn scan(root: &Path, recursive: bool) -> Result<Vec<FileEntry>> {
    Ok(scan_with_report(root, recursive)?.entries)
}

/// Result of a scan: the files found plus every entry that could not be read.
#[derive(Debug, Clone, Default)]
pub struct ScanReport {
    pub entries: Vec<FileEntry>,
    /// `(path, error text)` for entries that could not be read.
    pub unreadable: Vec<(PathBuf, String)>,
    /// `(path, reason)` for links that were neither scanned nor followed:
    /// symbolic links and junctions (see [`crate::links`]). Cloud
    /// placeholders and other reparse points are scanned as usual.
    pub skipped_links: Vec<(PathBuf, String)>,
}

/// A walk failure reduced to what the scanner needs (testable without a real OS error).
struct WalkFail {
    depth: usize,
    path: Option<PathBuf>,
    msg: String,
    source: Option<std::io::Error>,
}

fn note_error(unreadable: &mut Vec<(PathBuf, String)>, f: WalkFail) -> Result<()> {
    if f.depth == 0 {
        return Err(f.source.unwrap_or_else(|| std::io::Error::other(f.msg)).into());
    }
    unreadable.push((f.path.unwrap_or_default(), f.msg));
    Ok(())
}

pub fn scan_with_report(root: &Path, recursive: bool) -> Result<ScanReport> {
    walk_folder(root, recursive, true, None)
}

/// [`scan_with_report`] that never opens a file: kinds come from the file
/// names alone. For showing sizes and previews of a big folder at once; a
/// run always uses the full scan.
pub fn scan_quick(root: &Path, recursive: bool) -> Result<ScanReport> {
    walk_folder(root, recursive, false, None)
}

/// [`scan_with_report`] that stops with [`crate::Error::Cancelled`] once
/// `cancel` is set.
pub fn scan_cancellable(root: &Path, recursive: bool, cancel: &AtomicBool) -> Result<ScanReport> {
    walk_folder(root, recursive, true, Some(cancel))
}

fn walk_folder(root: &Path, recursive: bool, read_content: bool, cancel: Option<&AtomicBool>) -> Result<ScanReport> {
    let root = extend(root);
    std::fs::metadata(&root)?;
    let mut walk = WalkDir::new(&root).follow_links(false).sort_by_file_name();
    if !recursive {
        walk = walk.max_depth(1);
    }
    let mut out: Vec<FileEntry> = Vec::new();
    let mut unreadable: Vec<(PathBuf, String)> = Vec::new();
    let mut skipped_links: Vec<(PathBuf, String)> = Vec::new();
    let mut it = walk.into_iter();
    while let Some(next) = it.next() {
        if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
            return Err(crate::Error::Cancelled);
        }
        let entry = match next {
            Ok(e) => e,
            Err(e) => {
                let fail = WalkFail {
                    depth: e.depth(),
                    path: e.path().map(Path::to_path_buf),
                    msg: e.to_string(),
                    source: e.into_io_error(),
                };
                note_error(&mut unreadable, fail)?;
                continue;
            }
        };
        if entry.depth() == 0 {
            continue;
        }
        let is_dir = entry.file_type().is_dir();
        // Only symlinks and junctions are skipped; cloud placeholders and
        // other reparse points are ordinary entries (crate::links).
        let quick_link = entry.path_is_symlink() || entry.file_type().is_symlink();
        // Junctions only show in the full metadata, which opens the entry: a
        // quick scan asks for folders only.
        let link = if quick_link || (cfg!(windows) && (read_content || is_dir)) {
            match std::fs::symlink_metadata(entry.path()).and_then(|m| crate::links::entry_link(entry.path(), &m)) {
                Ok(l) => l,
                Err(e) => {
                    unreadable.push((entry.path().to_path_buf(), e.to_string()));
                    if is_dir {
                        it.skip_current_dir();
                    }
                    continue;
                }
            }
        } else {
            None
        };
        if let Some(reason) = link {
            skipped_links.push((entry.path().to_path_buf(), reason));
            if is_dir {
                it.skip_current_dir();
            }
            continue;
        }
        if is_dir && is_squeeze_temp(&entry.file_name().to_string_lossy()) {
            it.skip_current_dir();
            continue;
        }
        if !entry.file_type().is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_backup_zip(&name) {
            continue;
        }
        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(e) => {
                unreadable.push((entry.path().to_path_buf(), e.to_string()));
                continue;
            }
        };
        let ext_raw = entry.path().extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
        let (kind, ext) =
            if is_squeeze_temp(&name) { (FileKind::Other, ext_raw) } else { classify(entry.path(), &ext_raw, read_content) };
        out.push(FileEntry {
            path: entry.path().to_path_buf(),
            kind,
            ext,
            size: meta.len(),
            mtime: meta.modified().unwrap_or(std::time::UNIX_EPOCH),
            group: None,
        });
    }
    assign_groups(&mut out);
    Ok(ScanReport { entries: out, unreadable, skipped_links })
}

/// Stem used for grouping: lowercase, with a trailing media extension removed
/// from sidecar names (`P2.jpg.xmp` -> `p2`).
fn group_key(e: &FileEntry) -> (PathBuf, String) {
    let dir = e.path.parent().map(Path::to_path_buf).unwrap_or_default();
    let mut stem = e.path.file_stem().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default();
    if e.kind == FileKind::Sidecar {
        if let Some((s, x)) = stem.rsplit_once('.') {
            if IMAGE_EXTS.contains(&x) || VIDEO_EXTS.contains(&x) || RAW_EXTS.contains(&x) {
                stem = s.to_string();
            }
        }
    }
    (dir, stem)
}

/// FNV-1a 64 over lowercased parent dir, a NUL, and the lowercased stem.
/// Stable across runs and platforms (unlike `DefaultHasher`).
fn stable_group_id(dir: &Path, stem: &str) -> GroupId {
    let mut h: u64 = 0xcbf29ce484222325;
    let key = format!("{}\0{}", dir.to_string_lossy().to_lowercase(), stem);
    for b in key.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn assign_groups(entries: &mut [FileEntry]) {
    let mut map: BTreeMap<(PathBuf, String), Vec<usize>> = BTreeMap::new();
    for (i, e) in entries.iter().enumerate() {
        if e.kind != FileKind::Other {
            map.entry(group_key(e)).or_default().push(i);
        }
    }
    for ((dir, stem), idxs) in &map {
        let has = |k: FileKind| idxs.iter().any(|&i| entries[i].kind == k);
        let qualifies = has(FileKind::Sidecar) && idxs.len() > 1
            || has(FileKind::Raw) && idxs.len() > 1
            || has(FileKind::Image) && has(FileKind::Video);
        if qualifies {
            let id = stable_group_id(dir, stem);
            for &i in idxs {
                entries[i].group = Some(id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn child_error_is_recorded_root_error_fails() {
        let mut u = Vec::new();
        let child = WalkFail { depth: 1, path: Some("/x/locked".into()), msg: "permission denied".into(), source: None };
        note_error(&mut u, child).unwrap();
        assert_eq!(u, vec![(PathBuf::from("/x/locked"), "permission denied".to_string())]);
        let root = WalkFail { depth: 0, path: None, msg: "gone".into(), source: None };
        assert!(note_error(&mut u, root).is_err());
    }
}
