//! Small pictures for the UI: thumbnails of the chosen folder, and a
//! before/after pair of one compressed image (the "before" comes out of the
//! safety copy). Read-only: nothing here changes a file of the user.

use squeeze_core::scan;
use squeeze_core::tool::{FFMPEG, HEIF_DEC};
use squeeze_core::{FileEntry, FileKind};
use std::ffi::OsString;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const THUMBS: usize = 18;
const TIMEOUT: Duration = Duration::from_secs(8);
const IMAGE_EXTS: [&str; 9] = ["jpg", "jpeg", "png", "webp", "bmp", "tif", "tiff", "heic", "heif"];

/// Bumped to make thumbnail work in progress stop early (a run is starting).
static GENERATION: AtomicU64 = AtomicU64::new(0);

pub(crate) fn stop_thumbnails() {
    GENERATION.fetch_add(1, Ordering::SeqCst);
}

/// One compressed image next to its original, both as `data:` URLs.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Comparison {
    pub name: String,
    pub before: String,
    pub after: String,
    pub before_bytes: u64,
    pub after_bytes: u64,
    /// How many compressed images there are to pick from.
    pub choices: u64,
}

fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= c.len() {
                out.push(T[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn ext_of(p: &Path) -> String {
    p.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default()
}

/// Runs ffmpeg on `src` and returns the picture it writes to stdout.
fn ffmpeg_picture(src: &Path, filter: &str, codec: &[&str]) -> Option<Vec<u8>> {
    let mut a: Vec<OsString> = ["-v", "error", "-nostdin", "-threads", "1", "-i"].iter().map(OsString::from).collect();
    a.push(src.as_os_str().to_owned());
    a.extend(["-frames:v", "1", "-an", "-vf", filter].iter().map(OsString::from));
    a.extend(["-f", "image2pipe", "-c:v"].iter().map(OsString::from));
    a.extend(codec.iter().map(OsString::from));
    a.push("pipe:1".into());
    let out = FFMPEG.run_with_timeout(&a, TIMEOUT).ok()?;
    (out.status.success() && !out.stdout.is_empty()).then_some(out.stdout)
}

/// [`ffmpeg_picture`], going through heif-dec first for iPhone HEIC photos
/// (ffmpeg only sees one tile of them).
fn picture(src: &Path, filter: &str, codec: &[&str]) -> Option<Vec<u8>> {
    if !matches!(ext_of(src).as_str(), "heic" | "heif") {
        return ffmpeg_picture(src, filter, codec);
    }
    static N: AtomicU64 = AtomicU64::new(0);
    let stem = format!("quasar-heic-{}-{}", std::process::id(), N.fetch_add(1, Ordering::SeqCst));
    let tmp = std::env::temp_dir();
    let (input, png) = (tmp.join(format!("{stem}.heic")), tmp.join(format!("{stem}.png")));
    let made = fs::copy(src, &input).ok().and_then(|_| {
        HEIF_DEC.run_with_timeout(&[input.clone().into(), png.clone().into()], TIMEOUT).ok()?;
        ffmpeg_picture(&png, filter, codec)
    });
    let _ = fs::remove_file(&input);
    let _ = fs::remove_file(&png);
    made
}

fn data_url(mime: &str, bytes: &[u8]) -> String {
    format!("data:{mime};base64,{}", base64(bytes))
}

fn seed() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(1) | 1
}

fn shuffle<T>(v: &mut [T]) {
    let mut s = seed();
    for i in (1..v.len()).rev() {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        v.swap(i, (s % (i as u64 + 1)) as usize);
    }
}

/// Up to 18 small JPEG thumbnails of random photos (then videos) of `folder`.
pub(crate) fn thumbnails(folder: &Path, recursive: bool, picks: Option<Vec<std::path::PathBuf>>) -> Vec<String> {
    let gen = GENERATION.load(Ordering::SeqCst);
    let Ok(all) = scan::scan_quick(folder, recursive).map(|r| r.entries) else { return Vec::new() };
    let (mut images, mut videos): (Vec<FileEntry>, Vec<FileEntry>) = all
        .into_iter()
        .filter(|e| matches!(e.kind, FileKind::Image | FileKind::Video) && e.size < 1 << 30)
        .filter(|e| picks.as_ref().map_or(true, |p| p.iter().any(|x| e.path.starts_with(x))))
        .partition(|e| e.kind == FileKind::Image);
    shuffle(&mut images);
    shuffle(&mut videos);
    images.truncate(THUMBS * 2);
    images.extend(videos.into_iter().take(THUMBS));

    let next = AtomicUsize::new(0);
    let done: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let workers = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2).clamp(1, 4);
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| loop {
                if GENERATION.load(Ordering::SeqCst) != gen || done.lock().map_or(true, |d| d.len() >= THUMBS) {
                    break;
                }
                let Some(e) = images.get(next.fetch_add(1, Ordering::SeqCst)) else { break };
                let filter = "scale=172:116:force_original_aspect_ratio=increase,crop=172:116";
                if let Some(jpg) = picture(&e.path, filter, &["mjpeg", "-q:v", "6", "-pix_fmt", "yuvj420p"]) {
                    if let Ok(mut d) = done.lock() {
                        d.push(data_url("image/jpeg", &jpg));
                    }
                }
            });
        }
    });
    let mut out = done.into_inner().unwrap_or_default();
    out.truncate(THUMBS);
    out
}

/// Zip entry name to a path below `root`; `None` for anything that would leave it.
fn below(root: &Path, name: &str) -> Option<PathBuf> {
    let rel = Path::new(name);
    rel.components().all(|c| matches!(c, Component::Normal(_))).then(|| root.join(rel))
}

/// The `n`-th (wrapping) image of the safety copy that is now smaller on
/// disk, rendered before and after. `zoom` shows the centre at full size
/// instead of the whole picture. `None` when no image was made smaller.
pub(crate) fn compare(zip: &Path, folder: &Path, n: u64, zoom: bool) -> Option<Comparison> {
    let mut archive = zip::ZipArchive::new(fs::File::open(zip).ok()?).ok()?;
    let mut changed: Vec<(usize, PathBuf, u64, u64)> = Vec::new();
    for i in 0..archive.len() {
        let Ok(e) = archive.by_index_raw(i) else { continue };
        let Ok(name) = e.name() else { continue };
        if e.is_dir() || !IMAGE_EXTS.contains(&ext_of(Path::new(name.as_ref())).as_str()) {
            continue;
        }
        let Some(path) = below(folder, &name) else { continue };
        let Ok(meta) = fs::metadata(&path) else { continue };
        if meta.len() < e.size() {
            changed.push((i, path, e.size(), meta.len()));
        }
    }
    let choices = changed.len() as u64;
    // Try a few in turn: one odd file must not hide the whole preview.
    for k in 0..choices.min(5) {
        let (i, path, before_bytes, after_bytes) = &changed[((n + k) % choices) as usize];
        let original = std::env::temp_dir().join(format!("quasar-before-{}.{}", std::process::id(), ext_of(path)));
        let extracted = archive.by_index(*i).ok().and_then(|mut e| {
            let mut f = fs::File::create(&original).ok()?;
            std::io::copy(&mut e, &mut f).ok()
        });
        let filter = if zoom {
            "crop='min(iw,720)':'min(ih,460)'"
        } else {
            "scale='min(1280,iw)':'min(820,ih)':force_original_aspect_ratio=decrease"
        };
        let png = ["png", "-pix_fmt", "rgb24"];
        let pair = extracted.and_then(|_| Some((picture(&original, filter, &png)?, picture(path, filter, &png)?)));
        let _ = fs::remove_file(&original);
        if let Some((before, after)) = pair {
            return Some(Comparison {
                name: path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(),
                before: data_url("image/png", &before),
                after: data_url("image/png", &after),
                before_bytes: *before_bytes,
                after_bytes: *after_bytes,
                choices,
            });
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_the_standard() {
        for (i, o) in [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foobar", "Zm9vYmFy")] {
            assert_eq!(base64(i.as_bytes()), o);
        }
    }

    #[test]
    fn zip_names_cannot_leave_the_folder() {
        let root = Path::new("root");
        assert!(below(root, "a/b.jpg").is_some());
        assert!(below(root, "../b.jpg").is_none());
        assert!(below(root, "/b.jpg").is_none());
    }
}
