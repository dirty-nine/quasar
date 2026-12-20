//! Safe per-file pipeline: compress one file and replace the original only
//! when the result is verified, good enough and smaller.
//!
//! Steps, in order (the first that decides ends the run for the file):
//!
//! 1. Kind gate: sidecars, other files, RAW (unless `include_raw`), kinds
//!    switched off in the settings, our own temp files, symlinks and
//!    extensions no compressor handles are `Skipped(Unsupported)`.
//! 2. Snapshot (size, mtime, identity). A missing file is
//!    `Failed("file disappeared")`; a file that differs from its scan entry
//!    is `Failed` (the backup may hold the old content).
//! 3. Zero-byte, unreadable or undecodable files are `Skipped(Corrupt)`; a
//!    file whose content is another format than its extension says (a PNG
//!    named `.jpg`) is `Skipped(Unsupported)`.
//! 4. Read-only file: `Skipped(ReadOnly)`. In use / locked (opening it for
//!    writing fails with a sharing violation, busy or permission error, or
//!    another handle holds an exclusive lock): `Skipped(Locked)`.
//! 5. Compress to a uniquely named hidden temp file inside `temp_dir`
//!    (same extension as the original). Adapter errors are `Failed(msg)`,
//!    except [`Error::Skip`] which becomes `Skipped(reason)`.
//! 6. Verify the candidate: same format family, decodes cleanly.
//! 7. Quality gate: lossy modes need `quality::passes(ssim)`; Lossless needs
//!    SSIM == 1.0 (within 1e-6) for images and video (video compares every
//!    5th frame; lossless video is also fully decoded). An SSIM error
//!    never replaces: it is `Failed("quality check failed: ...")`.
//!    In a lossy mode, an image skipped for quality (by this gate or by
//!    the adapter) is tried once more in `Mode::Lossless` with the
//!    format's lossless technique (if enabled); that result goes through
//!    every step again (see [`process_file`]).
//! 8. Size gate: `after <= before * (1 - min_gain_pct/100)` and `after <
//!    before`, else `Skipped(NotSmaller)`.
//! 9. Copy metadata (GPS stripped only with `strip_metadata`; plus the
//!    compressor's `metadata_extra_args`, e.g. HEIC's `-Orientation#=1`), re-check the
//!    size gate (metadata adds bytes), copy permissions/owner and
//!    timestamps.
//! 10. Re-snapshot the original: missing is `Failed("file disappeared")`,
//!     different is `Failed("changed during processing")`.
//! 11. fsync the candidate, atomically rename it onto the entry's own path,
//!     fsync the directory. The rename is `std::fs::rename`: `rename(2)` on
//!     Unix, `MoveFileExW(MOVEFILE_REPLACE_EXISTING)` semantics on Windows.
//!     A cross-volume `temp_dir` makes the rename fail: `Failed`, never a
//!     copy-then-delete.
//!
//! Cancellation: when the thread's ambient [`crate::cancel::CancelToken`]
//! is cancelled, a running sidecar is killed and the file ends as
//! `Skipped(Cancelled)` (also checked before starting and right before the
//! final rename, so a cancelled run never replaces a file it had not
//! already replaced). The temp files are removed as on every other path.
//!
//! The original is never opened for writing except the brief lock probe
//! (no truncation, no writes) and is only ever changed by the final
//! rename. Every temp file and scratch directory is removed by a drop guard
//! on every path, including a panicking adapter.

use crate::adapters::{abs, heic};
use crate::compressor::Registry;
use crate::{cancel, metadata, quality, Error, FileEntry, FileKind, Mode, Outcome, Settings, SkipReason};
use std::ffi::OsString;
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Every `Outcome::Failed` caused by a full disk starts with this, so a
/// scheduler can stop the run instead of failing file after file.
pub const DISK_FULL: &str = "disk full";

/// Marker in the names of every temp file and directory the pipeline and
/// the adapters create (`.name.squeeze-...`).
pub const TEMP_MARKER: &str = ".squeeze-";

/// Formats exiftool cannot write. The adapter (ffmpeg) carries their
/// metadata itself; GPS cannot be stripped from them.
const METADATA_UNWRITABLE: [&str; 5] = ["bmp", "dib", "mkv", "webm", "avi"];

/// Lossless images must compare at least this similar.
const LOSSLESS_SSIM: f32 = 1.0 - 1e-6;

type Step<T> = std::result::Result<T, Outcome>;

/// Compresses `entry` and, if the result is verified, good enough and
/// smaller, atomically replaces the original with it. Never panics; the
/// original is untouched on every outcome except `Replaced`.
///
/// `temp_dir` must be on the same volume as the file (callers pass the
/// file's parent directory by default).
pub fn process_file(entry: &FileEntry, reg: &Registry, s: &Settings, temp_dir: &Path) -> Outcome {
    let first = attempt(entry, reg, s, temp_dir);
    if first != skipped(SkipReason::QualityBelowThreshold) || cancel::is_cancelled() {
        return first;
    }
    let Some(lossless) = lossless_fallback(entry, reg, s) else { return first };
    // The lossy result was not good enough: try the format's lossless
    // technique, as a best-effort second chance.
    // - A replacement wins.
    // - A cancel is reported, so that resume processes the file again.
    // - The file vanishing is reported (it is a fact about the file).
    // - Anything else keeps the quality skip: another skip (not smaller,
    //   ...), and also a FAILED retry (tool missing or crashing, disk full,
    //   output that does not decode). The original is untouched in all of
    //   these (nothing is renamed over it until every gate passed), and the
    //   job the user asked for, the lossy compression, did end in a quality
    //   skip; reporting the retry's error instead would flag a healthy file
    //   as failed. The estimator counts a failing retry the same way (0 saved).
    match attempt(entry, reg, &lossless, temp_dir) {
        o @ (Outcome::Replaced { .. } | Outcome::Skipped(SkipReason::Cancelled)) => o,
        o @ Outcome::Failed(_) if fs::symlink_metadata(&entry.path).is_err_and(|e| e.kind() == ErrorKind::NotFound) => o,
        _ => first,
    }
}

/// Settings for the lossless retry of an image whose lossy result failed
/// the quality gate: same settings in `Mode::Lossless`, when the mode was
/// lossy, the file is an image and a compressor handles its extension
/// losslessly, and [`lossless_retry_can_gain`] for the file. Video never
/// falls back (lossless video is larger, slow).
pub(crate) fn lossless_fallback(entry: &FileEntry, reg: &Registry, s: &Settings) -> Option<Settings> {
    if matches!(s.mode, Mode::Lossless) || entry.kind != FileKind::Image {
        return None;
    }
    let ext = entry.path.extension()?.to_string_lossy().to_lowercase();
    if !lossless_retry_can_gain(&entry.path, &ext) {
        return None;
    }
    let lossless = Settings { mode: Mode::Lossless, retry: true, ..s.clone() };
    reg.for_file(&ext, &lossless).map(|_| lossless)
}

/// False when the format's lossless technique re-encodes the decoded pixels
/// of a lossy source, which is (practically always) much larger than that
/// source, so a retry would only cost time: HEIC/HEIF (lossy by nature; its
/// adapter offers no lossless mode either) and a lossy (`VP8 `) WebP.
/// JPEG (jpegtran keeps the DCT data), PNG, GIF, TIFF, BMP and lossless WebP
/// have a technique that can be meaningfully smaller.
pub(crate) fn lossless_retry_can_gain(path: &Path, ext: &str) -> bool {
    match ext {
        "heic" | "heif" => false,
        "webp" => crate::adapters::webp::is_lossy(path) != Some(true),
        _ => true,
    }
}

fn attempt(entry: &FileEntry, reg: &Registry, s: &Settings, temp_dir: &Path) -> Outcome {
    let outcome = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(entry, reg, s, temp_dir))) {
        Ok(Ok(o)) | Ok(Err(o)) => o,
        Err(p) => failed(format!("internal error: {}", panic_message(p.as_ref()))),
    };
    // A failure while the run is being cancelled is the cancel (a killed
    // tool), not a property of the file.
    let outcome = match outcome {
        Outcome::Failed(_) if cancel::is_cancelled() => cancelled(),
        o => o,
    };
    // Whatever step noticed it, a file that vanished mid-run is reported as such.
    match outcome {
        Outcome::Failed(_) if fs::symlink_metadata(&entry.path).is_err_and(|e| e.kind() == ErrorKind::NotFound) => gone(),
        o => o,
    }
}

fn skipped(r: SkipReason) -> Outcome {
    Outcome::Skipped(r)
}

fn failed(m: impl Into<String>) -> Outcome {
    Outcome::Failed(m.into())
}

/// The text of a panic payload.
pub(crate) fn panic_message(p: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = p.downcast_ref::<&str>() {
        s.to_string()
    } else if let Some(s) = p.downcast_ref::<String>() {
        s.clone()
    } else {
        "unexpected panic while processing the file".to_string()
    }
}

fn cancelled() -> Outcome {
    Outcome::Skipped(SkipReason::Cancelled)
}

fn gone() -> Outcome {
    failed("file disappeared")
}

fn is_disk_full_text(m: &str) -> bool {
    let m = m.to_lowercase();
    m.contains("no space left") || m.contains("disk full") || m.contains("not enough space")
}

/// `Failed` for an error, tagged [`DISK_FULL`] when the disk is full.
fn fail_with(context: &str, e: &Error) -> Outcome {
    if matches!(e, Error::Cancelled) {
        return cancelled();
    }
    let full = matches!(e, Error::Io(io) if io.kind() == ErrorKind::StorageFull) || is_disk_full_text(&e.to_string());
    if full {
        failed(format!("{DISK_FULL}: {context}: {e}"))
    } else {
        failed(format!("{context}: {e}"))
    }
}

fn run(entry: &FileEntry, reg: &Registry, s: &Settings, temp_dir: &Path) -> Step<Outcome> {
    if cancel::is_cancelled() {
        return Err(cancelled());
    }
    let path = entry.path.as_path();
    let ext = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();

    // 1. Kind gate.
    let wanted = match entry.kind {
        FileKind::Image => s.images,
        FileKind::Video => s.videos,
        FileKind::Raw => s.include_raw,
        FileKind::Sidecar | FileKind::Other => false,
    };
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if !wanted || name.is_empty() || (name.starts_with('.') && name.contains(TEMP_MARKER)) {
        return Err(skipped(SkipReason::Unsupported));
    }

    // 2. Snapshot before anything reads the file (keeps its access time).
    let snap = Snap::take(path)?;
    if !snap.regular {
        return Err(skipped(SkipReason::Unsupported));
    }
    let scanned_mtime_known = entry.mtime != UNIX_EPOCH;
    if snap.len != entry.size || (scanned_mtime_known && snap.modified != Some(entry.mtime)) {
        return Err(failed("file changed since it was scanned; scan again before compressing"));
    }

    // 3. Corrupt / wrong extension / unrouted.
    if snap.len == 0 {
        return Err(skipped(SkipReason::Corrupt));
    }
    match sniff(path) {
        Ok(Some(kind)) if family(&kind) != family(&ext) => return Err(skipped(SkipReason::Unsupported)),
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => return Err(gone()),
        Err(e) if is_in_use(&e, cfg!(windows)) => return Err(skipped(SkipReason::Locked)),
        Err(_) => return Err(skipped(SkipReason::Corrupt)),
    }
    // GIFs are always left as they are (no gifsicle is shipped).
    if ext == "gif" {
        return Err(skipped(SkipReason::Unsupported));
    }
    let Some(compressor) = reg.for_file(&ext, s) else {
        return Err(skipped(SkipReason::Unsupported));
    };
    let video = entry.kind == FileKind::Video;
    let heif = matches!(ext.as_str(), "heic" | "heif");
    let scratch = if heif { Some(ScratchDir::create(temp_dir, &name).map_err(|e| fail_with("could not create a work folder", &e.into()))?) } else { None };
    let original_view = match &scratch {
        Some(dir) => match heif_png(path, &dir.0.join("original")) {
            Ok(Some(p)) => p,
            Ok(None) => return Err(skipped(SkipReason::Corrupt)),
            Err(e) => return Err(fail_with("could not decode the original", &e)),
        },
        None => path.to_path_buf(),
    };
    // JPEGs are only checked for completeness, in process (no ffmpeg start).
    let jpeg = matches!(ext.as_str(), "jpg" | "jpeg");
    match if jpeg { complete(&original_view) } else { decodes(&original_view, video, false) } {
        Ok(true) => {}
        Ok(false) => return Err(skipped(SkipReason::Corrupt)),
        Err(e) => return Err(fail_with("could not check the original", &e)),
    }

    // 4. Read-only, locked.
    if snap.readonly {
        return Err(skipped(SkipReason::ReadOnly));
    }
    check_not_locked(path)?;

    // 5. Compress into a temp file next to the original.
    let cand = TempFile::create(temp_dir, &name).map_err(|e| match e.kind() {
        ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem => skipped(SkipReason::ReadOnly),
        _ => fail_with("could not create a temp file", &e.into()),
    })?;
    let c = cand.path();
    match compressor.compress(path, c, s) {
        Ok(()) => {}
        Err(Error::Skip(r, _)) => return Err(skipped(r)),
        Err(e) => return Err(fail_with("compression failed", &e)),
    }
    let after = file_len(c)?;
    if after == 0 {
        return Err(failed("the compressor produced no output"));
    }

    // 6. Verify the candidate.
    match sniff(c) {
        Ok(Some(kind)) if family(&kind) != family(&ext) => {
            return Err(failed(format!("the compressed file is a different format ({kind})")))
        }
        Ok(_) => {}
        Err(e) => return Err(fail_with("could not read the compressed file", &e.into())),
    }
    let lossless = matches!(s.mode, Mode::Lossless);
    let candidate_view = match &scratch {
        Some(dir) => match heif_png(c, &dir.0.join("candidate")) {
            Ok(Some(p)) => p,
            Ok(None) => return Err(failed("the compressed file does not decode")),
            Err(e) => return Err(fail_with("could not decode the compressed file", &e)),
        },
        None => c.to_path_buf(),
    };
    match if jpeg { Ok(true) } else { decodes(&candidate_view, video, video && lossless) } {
        Ok(true) => {}
        Ok(false) => return Err(failed("the compressed file does not decode")),
        Err(e) => return Err(fail_with("could not check the compressed file", &e)),
    }

    // 7. Quality gate. An SSIM error is never a pass.
    // Quick compares nothing. Perfect trusts its lossless JPEG tool, but the
    // fallback after a failed check is still verified.
    if !s.quick && !(jpeg && lossless && !s.retry) {
        let _busy = video.then(|| crate::activity::Guard::new("Checking a video"));
        let score = if jpeg {
            quality::jpeg_ssim(&original_view, &candidate_view)
        } else {
            quality::ssim(&original_view, &candidate_view)
        }
        .map_err(|e| fail_with("quality check failed", &e))?;
        let ok = if lossless { score >= LOSSLESS_SSIM } else { quality::passes(score, s) };
        if !ok {
            return Err(skipped(SkipReason::QualityBelowThreshold));
        }
    }
    drop(scratch);

    // 8. Size gate.
    let before = snap.len;
    size_gate(before, after, s)?;

    // 9. Metadata, permissions, timestamps (no reads of the original after).
    // The JPEG paths keep the metadata themselves; exiftool only strips GPS.
    if !METADATA_UNWRITABLE.contains(&ext.as_str()) && (!jpeg || s.strip_metadata) {
        metadata::copy_metadata_with(path, c, s.strip_metadata, compressor.metadata_extra_args())
            .map_err(|e| fail_with("could not copy metadata", &e))?;
    }
    let after = file_len(c)?;
    size_gate(before, after, s)?;
    snap.apply_permissions(c)?;
    metadata::copy_timestamps(path, c).map_err(|e| fail_with("could not copy timestamps", &e))?;
    // Restore the times seen before this run read the file (the reads above
    // may have advanced its access time).
    filetime::set_file_times(c, snap.atime, snap.mtime)
        .map_err(|e| fail_with("could not copy timestamps", &e.into()))?;
    // No forced disk flush (accepted risk): a power cut can lose this file.

    // 10. The original must still be the file we started with.
    let now = Snap::take(path)?;
    if !snap.same_file_and_content(&now) {
        return Err(failed("changed during processing"));
    }

    // 11. Atomic replace of the entry's own path (not once cancelled).
    if cancel::is_cancelled() {
        return Err(cancelled());
    }
    fs::rename(c, path).map_err(|e| {
        if is_in_use(&e, cfg!(windows)) {
            skipped(SkipReason::Locked)
        } else {
            fail_with("could not replace the original", &e.into())
        }
    })?;
    cand.disarm();
    sync_parent(path);
    Ok(Outcome::Replaced { before, after })
}

/// True when `after` clears the size gate (`min_gain_pct` clamped to
/// 0..=100, NaN treated as 5).
pub(crate) fn passes_size_gate(before: u64, after: u64, s: &Settings) -> bool {
    let gain = if s.min_gain_pct.is_finite() { s.min_gain_pct.clamp(0.0, 100.0) } else { 5.0 };
    let limit = before as f64 * (1.0 - gain as f64 / 100.0);
    after < before && (after as f64) <= limit
}

fn size_gate(before: u64, after: u64, s: &Settings) -> Step<()> {
    if passes_size_gate(before, after, s) {
        Ok(())
    } else {
        Err(skipped(SkipReason::NotSmaller))
    }
}

fn file_len(p: &Path) -> Step<u64> {
    fs::metadata(p).map(|m| m.len()).map_err(|e| fail_with("could not read the compressed file", &e.into()))
}

/// What the original looked like when the run started.
struct Snap {
    regular: bool,
    len: u64,
    modified: Option<SystemTime>,
    mtime: filetime::FileTime,
    atime: filetime::FileTime,
    readonly: bool,
    perms: fs::Permissions,
    #[cfg(unix)]
    id: (u64, u64),
    #[cfg(unix)]
    owner: (u32, u32),
}

impl Snap {
    fn take(p: &Path) -> Step<Snap> {
        let md = match fs::symlink_metadata(p) {
            Ok(m) => m,
            Err(e) if e.kind() == ErrorKind::NotFound => return Err(gone()),
            Err(e) => return Err(fail_with("could not read the file", &e.into())),
        };
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Ok(Snap {
            regular: md.file_type().is_file(),
            len: md.len(),
            modified: md.modified().ok(),
            mtime: filetime::FileTime::from_last_modification_time(&md),
            atime: filetime::FileTime::from_last_access_time(&md),
            readonly: md.permissions().readonly(),
            perms: md.permissions(),
            #[cfg(unix)]
            id: (md.dev(), md.ino()),
            #[cfg(unix)]
            owner: (md.uid(), md.gid()),
        })
    }

    fn same_file_and_content(&self, now: &Snap) -> bool {
        let same = now.regular && self.len == now.len && self.mtime == now.mtime;
        #[cfg(unix)]
        let same = same && self.id == now.id;
        same
    }

    /// Gives the candidate the original's permissions (and owner on Unix).
    fn apply_permissions(&self, c: &Path) -> Step<()> {
        fs::set_permissions(c, self.perms.clone())
            .map_err(|e| fail_with("could not copy file permissions", &e.into()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let md = fs::metadata(c).map_err(|e| fail_with("could not read the compressed file", &e.into()))?;
            if (md.uid(), md.gid()) != self.owner {
                std::os::unix::fs::chown(c, Some(self.owner.0), Some(self.owner.1))
                    .map_err(|e| fail_with("could not keep the file's owner", &e.into()))?;
            }
        }
        Ok(())
    }
}

/// Opens the file for writing (no truncation, nothing written) and tries an
/// exclusive lock, to find files another program is using.
fn check_not_locked(p: &Path) -> Step<()> {
    let mut o = fs::OpenOptions::new();
    o.read(true).write(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_SHARE_READ only: fails with a sharing violation if anyone
        // else has the file open for writing or deleting.
        o.share_mode(0x1);
    }
    let f = match o.open(p) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Err(gone()),
        Err(e) if e.kind() == ErrorKind::ReadOnlyFilesystem => return Err(skipped(SkipReason::ReadOnly)),
        Err(e) if is_lock_error(&e) => return Err(skipped(SkipReason::Locked)),
        Err(e) => return Err(fail_with("could not open the file", &e.into())),
    };
    let r = match f.try_lock() {
        Ok(()) => {
            let _ = f.unlock();
            Ok(())
        }
        Err(fs::TryLockError::WouldBlock) => Err(skipped(SkipReason::Locked)),
        // Filesystems without lock support: the open above is the check.
        Err(fs::TryLockError::Error(e)) if e.kind() == ErrorKind::Unsupported => Ok(()),
        Err(fs::TryLockError::Error(_)) => Err(skipped(SkipReason::Locked)),
    };
    drop(f);
    r
}

/// Errors from opening the original for writing that mean another program
/// is using it: [`is_in_use`] plus permission / would-block errors.
fn is_lock_error(e: &std::io::Error) -> bool {
    is_in_use(e, cfg!(windows))
        || matches!(e.kind(), ErrorKind::PermissionDenied | ErrorKind::WouldBlock)
}

/// True when an open or rename failed because the file is in use. Windows
/// (`windows`): ERROR_SHARING_VIOLATION (32) or ERROR_LOCK_VIOLATION (33).
/// Unix: EBUSY or ETXTBSY. Pure, so it is unit-tested for both platforms.
fn is_in_use(e: &std::io::Error, windows: bool) -> bool {
    if windows {
        matches!(e.raw_os_error(), Some(32) | Some(33))
    } else {
        matches!(e.kind(), ErrorKind::ResourceBusy | ErrorKind::ExecutableFileBusy)
    }
}

/// Content type from the file's magic bytes (`infer` extension), if known.
fn sniff(p: &Path) -> std::io::Result<Option<String>> {
    let mut buf = vec![0u8; 8192];
    let mut f = fs::File::open(p)?;
    let mut n = 0;
    while n < buf.len() {
        let k = f.read(&mut buf[n..])?;
        if k == 0 {
            break;
        }
        n += k;
    }
    Ok(infer::get(&buf[..n]).map(|t| t.extension().to_string()))
}

/// Collapses extensions of one container/format family.
fn family(ext: &str) -> &str {
    match ext {
        "jpg" | "jpeg" | "jpe" | "jfif" => "jpeg",
        "tif" | "tiff" => "tiff",
        "heic" | "heif" => "heif",
        "png" | "apng" => "png",
        "mp4" | "mov" | "m4v" | "3gp" | "qt" => "isobmff",
        "mkv" | "webm" => "matroska",
        "bmp" | "dib" => "bmp",
        e => e,
    }
}

/// True if ffmpeg decodes the first video frame (or, with `full`, every
/// frame) without error. Images must decode without any error message;
/// `Err` only when ffmpeg cannot be run.
fn complete(p: &Path) -> crate::Result<bool> {
    Ok(crate::adapters::jpeg::is_complete(p)?)
}

fn decodes(p: &Path, video: bool, full: bool) -> crate::Result<bool> {
    let mut a: Vec<OsString> = ["-nostdin", "-hide_banner", "-v", "error"].map(OsString::from).to_vec();
    if !video || full {
        a.push("-xerror".into());
    }
    a.extend(["-i".into(), abs(p).into(), "-map".into(), "0:v:0".into()]);
    if !full {
        a.extend(["-frames:v".into(), "1".into()]);
    }
    a.extend(["-f".into(), "null".into(), "-".into()]);
    let out = crate::tool::FFMPEG.run(&a)?;
    Ok(out.status.success() && (video || String::from_utf8_lossy(&out.stderr).trim().is_empty()))
}

/// Decodes a HEIC/HEIF (primary image) to PNG with libheif, since ffmpeg
/// may not read HEIF. `Ok(None)` when it does not decode. On Windows a
/// non-ASCII path is decoded through a plain-path copy
/// ([`crate::tool_paths`]); the PNG ends up in `dir` either way.
pub(crate) fn heif_png(src: &Path, dir: &Path) -> crate::Result<Option<PathBuf>> {
    fs::create_dir(dir)?;
    let src = abs(src);
    let st = crate::tool_paths::Staging::new(&src, dir)?;
    let work = st.out_dir(dir);
    let out = work.join("decoded.png");
    let r = heic::decoder().run(&[st.input().into(), out.clone().into()])?;
    if !r.status.success() {
        return Ok(None);
    }
    let found = if out.is_file() {
        Some(out)
    } else {
        // Several images: libheif writes decoded-1.png, decoded-2.png, ...
        fs::read_dir(work)?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x == "png"))
            .min()
    };
    match found {
        Some(p) if st.is_staged() => {
            let dest = dir.join("decoded.png");
            fs::copy(&p, &dest)?;
            Ok(Some(dest))
        }
        other => Ok(other),
    }
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// `.stem.squeeze-<tag>-<pid>-<n><.ext>`; the stem is shortened so the name
/// (plus an adapter's own prefix) stays under file-name limits.
fn temp_name(name: &str, tag: &str, with_ext: bool) -> String {
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s, format!(".{e}")),
        _ => (name, String::new()),
    };
    let stem: String = stem.chars().take(60).collect();
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let ext = if with_ext { ext } else { String::new() };
    format!(".{stem}{TEMP_MARKER}{tag}-{}-{n}{ext}", std::process::id())
}

/// The candidate file; removed on drop unless it was renamed into place.
struct TempFile {
    path: PathBuf,
    armed: bool,
}

impl TempFile {
    /// Creates a new, empty, uniquely named file (never an existing one).
    fn create(dir: &Path, name: &str) -> std::io::Result<TempFile> {
        let mut last = None;
        for _ in 0..64 {
            let path = dir.join(temp_name(name, "tmp", true));
            match fs::OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(_) => return Ok(TempFile { path, armed: true }),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => last = Some(e),
                Err(e) => return Err(e),
            }
        }
        Err(last.unwrap_or_else(|| std::io::Error::other("no free temp file name")))
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// A scratch directory for decoded views; removed with its content on drop.
struct ScratchDir(PathBuf);

impl ScratchDir {
    fn create(dir: &Path, name: &str) -> std::io::Result<ScratchDir> {
        let mut last = None;
        for _ in 0..64 {
            let path = dir.join(temp_name(name, "view", false));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(ScratchDir(path)),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => last = Some(e),
                Err(e) => return Err(e),
            }
        }
        Err(last.unwrap_or_else(|| std::io::Error::other("no free work folder name")))
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Makes the rename durable (Unix); best effort.
fn sync_parent(p: &Path) {
    #[cfg(unix)]
    if let Some(dir) = p.parent() {
        let dir = if dir.as_os_str().is_empty() { Path::new(".") } else { dir };
        if let Ok(d) = fs::File::open(dir) {
            let _ = d.sync_all();
        }
    }
    #[cfg(not(unix))]
    let _ = p;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_gate_rules() {
        let s = Settings::default(); // 5 %
        assert!(size_gate(1000, 950, &s).is_ok());
        assert!(size_gate(1000, 951, &s).is_err());
        assert!(size_gate(1000, 1000, &Settings { min_gain_pct: 0.0, ..s.clone() }).is_err());
        assert!(size_gate(1000, 1100, &Settings { min_gain_pct: -50.0, ..s.clone() }).is_err());
        assert!(size_gate(1000, 999, &Settings { min_gain_pct: f32::NAN, ..s.clone() }).is_err());
        assert!(size_gate(1000, 100, &Settings { min_gain_pct: 150.0, ..s }).is_err());
    }

    #[test]
    fn temp_names_are_hidden_unique_and_keep_the_extension() {
        let a = temp_name("-x y.JPG", "tmp", true);
        let b = temp_name("-x y.JPG", "tmp", true);
        assert_ne!(a, b);
        assert!(a.starts_with(".-x y.squeeze-tmp-") && a.ends_with(".JPG"), "{a}");
        let long = "é".repeat(200) + ".jpg";
        assert!(temp_name(&long, "tmp", true).chars().count() < 120);
        assert!(temp_name(".hidden", "view", false).starts_with("..hidden.squeeze-view-"));
    }

    #[test]
    fn in_use_classifier_windows_codes() {
        use std::io::Error as E;
        // ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION: in use on Windows.
        assert!(is_in_use(&E::from_raw_os_error(32), true));
        assert!(is_in_use(&E::from_raw_os_error(33), true));
        // ERROR_ACCESS_DENIED / ERROR_NOT_SAME_DEVICE are real failures.
        assert!(!is_in_use(&E::from_raw_os_error(5), true));
        assert!(!is_in_use(&E::from_raw_os_error(17), true));
        assert!(!is_in_use(&E::new(ErrorKind::StorageFull, "full"), true));
    }

    #[cfg(unix)]
    #[test]
    fn in_use_classifier_unix_codes() {
        use std::io::Error as E;
        // EBUSY and ETXTBSY (16 and 26 on Linux and macOS).
        assert!(is_in_use(&E::from_raw_os_error(16), false));
        assert!(is_in_use(&E::from_raw_os_error(26), false));
        // 32 is EPIPE on Unix, not a sharing violation; EXDEV (18) and
        // EACCES (13) are failures.
        assert!(!is_in_use(&E::from_raw_os_error(32), false));
        assert!(!is_in_use(&E::from_raw_os_error(18), false));
        assert!(!is_in_use(&E::from_raw_os_error(13), false));
    }

    #[test]
    fn families() {
        assert_eq!(family("jpg"), family("jpeg"));
        assert_eq!(family("mov"), family("mp4"));
        assert_ne!(family("png"), family("jpeg"));
        assert_eq!(family("heif"), family("heic"));
    }
}
