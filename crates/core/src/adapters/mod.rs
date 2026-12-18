//! Image adapters: one `Compressor` per format family, each wrapping a
//! command-line sidecar. Shared helpers live here.

pub mod bmp_tiff;
pub mod gif;
pub mod heic;
pub mod heif_aux;
pub mod jpeg;
pub mod png;
pub mod video;
pub mod webp;

use crate::compressor::Registry;
use crate::tool::Tool;
use crate::{Error, Mode, Result, Settings, SkipReason};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::process::Output;

/// Registers every image adapter.
pub fn register_all(r: &mut Registry) {
    r.register(Box::new(jpeg::JpegAdapter));
    r.register(Box::new(png::PngAdapter));
    r.register(Box::new(webp::WebpAdapter));
    r.register(Box::new(gif::GifAdapter));
    r.register(Box::new(bmp_tiff::BmpTiffAdapter));
    r.register(Box::new(heic::HeicAdapter));
    r.register(Box::new(video::VideoCompressor));
}

/// Encoder quality (1..=100) for a mode; `None` for lossless.
pub(crate) fn quality(mode: &Mode) -> Option<u8> {
    match mode {
        Mode::Lossless => None,
        Mode::VisuallyLossless => Some(82),
        Mode::Lossy { quality } => Some((*quality).clamp(1, 100)),
    }
}

pub(crate) fn os<S: AsRef<OsStr>>(items: &[S]) -> Vec<OsString> {
    items.iter().map(|s| s.as_ref().to_os_string()).collect()
}

/// Makes a path absolute so a name like `-x.jpg` can never be parsed as a
/// tool option. Does not touch the filesystem.
pub(crate) fn abs(p: &Path) -> PathBuf {
    std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf())
}

/// Picks the technique for a mode: the preferred one if enabled, else the
/// lossless fallback if enabled, else an error (a disabled tool never runs).
pub(crate) fn pick(
    s: &Settings,
    preferred: &'static str,
    fallback: Option<&'static str>,
) -> Result<&'static str> {
    if s.technique_enabled(preferred) {
        return Ok(preferred);
    }
    match fallback {
        Some(f) if s.technique_enabled(f) => Ok(f),
        _ => Err(Error::skip(
            SkipReason::Unsupported,
            format!("technique `{preferred}` is not enabled in the settings"),
        )),
    }
}

/// Runs a tool and turns a non-zero exit (or a missing output) into `Err`.
pub(crate) fn run_checked(tool: &Tool, args: &[OsString]) -> Result<Output> {
    let out = tool.run(args)?;
    if !out.status.success() {
        return Err(failure(tool, &out));
    }
    Ok(out)
}

/// The error for a tool run that exited unsuccessfully.
pub(crate) fn failure(tool: &Tool, out: &Output) -> Error {
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let msg = if stderr.trim().is_empty() { stdout } else { stderr };
    Error::Tool(format!("`{}` failed ({}): {}", tool.name, out.status, msg.trim()))
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// A temp file next to the final output. The output path is only written
/// (by atomic rename) on `commit`; dropping an uncommitted `Staged` removes
/// the partial file.
pub(crate) struct Staged {
    tmp: PathBuf,
    output: PathBuf,
    done: bool,
}

impl Staged {
    /// `tag` distinguishes several stages of one job.
    pub fn new(output: &Path, tag: &str) -> Staged {
        let name = output.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let (stem, ext) = match name.rsplit_once('.') {
            Some((s, e)) => (s.to_string(), format!(".{e}")),
            None => (name.clone(), String::new()),
        };
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = output.with_file_name(format!(".{stem}.squeeze-{tag}-{}-{n}{ext}", std::process::id()));
        let _ = std::fs::remove_file(&tmp);
        Staged { tmp, output: output.to_path_buf(), done: false }
    }

    pub fn path(&self) -> &Path {
        &self.tmp
    }

    /// Verifies the staged file is non-empty and moves it onto the output.
    pub fn commit(mut self) -> Result<()> {
        let len = std::fs::metadata(&self.tmp).map(|m| m.len()).unwrap_or(0);
        if len == 0 {
            return Err(Error::Tool("tool produced no output".to_string()));
        }
        std::fs::rename(&self.tmp, &self.output)?;
        self.done = true;
        Ok(())
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        if !self.done {
            let _ = std::fs::remove_file(&self.tmp);
        }
    }
}

pub(crate) fn require_exists(input: &Path) -> Result<()> {
    if input.is_file() {
        Ok(())
    } else {
        Err(Error::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("input not found: {}", input.display()),
        )))
    }
}

/// Windows ANSI argv (final review I1): with the Windows rule applied, every
/// path a C tool receives is plain ASCII, also for a folder and file name in
/// Cyrillic with an accent, and the adapters still produce their output.
#[cfg(test)]
mod windows_argv_tests {
    use crate::compressor::Compressor;
    use crate::tool::{self, Tool};
    use crate::tool_paths::SIMULATE_WINDOWS;
    use crate::{Mode, Settings};
    use std::path::{Path, PathBuf};

    /// Tools that read argv in the ANSI code page on Windows.
    /// (`heif-convert` is the older name of `heif-dec`, used when that is absent.)
    const ANSI_TOOLS: [&str; 9] =
        ["cjpeg", "djpeg", "jpegtran", "pngquant", "gifsicle", "tiffcp", "heif-enc", "heif-dec", "heif-convert"];

    fn have(tools: &[&Tool]) -> bool {
        let missing: Vec<&str> = tools.iter().filter(|t| t.locate().is_err()).map(|t| t.name).collect();
        if missing.is_empty() {
            return true;
        }
        assert!(std::env::var("SQUEEZE_REQUIRE_TOOLS").as_deref() != Ok("1"), "missing tools: {missing:?}");
        eprintln!("SKIPPED: missing tools {missing:?}");
        false
    }

    fn make(dir: &Path, name: &str, extra: &[&str]) -> PathBuf {
        let p = dir.join(name);
        let ok = std::process::Command::new(tool::FFMPEG.locate().unwrap())
            .args(["-v", "error", "-f", "lavfi", "-i", "testsrc=size=96x64:rate=5", "-frames:v", "1"])
            .args(extra)
            .arg("-y")
            .arg(&p)
            .status()
            .unwrap()
            .success();
        assert!(ok, "make {name}");
        p
    }

    fn check(runs: &[(String, Vec<std::ffi::OsString>)], what: &str) {
        let ansi: Vec<_> = runs.iter().filter(|(n, _)| ANSI_TOOLS.contains(&n.as_str())).collect();
        assert!(!ansi.is_empty(), "{what}: no C tool ran ({runs:?})");
        for (name, args) in ansi {
            for a in args {
                assert!(a.to_str().is_some_and(|s| s.is_ascii()), "{what}: `{name}` got a non-ASCII argument {a:?}");
            }
        }
    }

    #[test]
    fn every_c_tool_argument_is_ascii_for_a_cyrillic_folder() {
        use tool::*;
        if !have(&[&FFMPEG, &CJPEG, &DJPEG, &JPEGTRAN, &PNGQUANT, &GIFSICLE, &TIFFCP, &HEIF_ENC, &super::heic::decoder(), &EXIFTOOL, &OXIPNG]) {
            return;
        }
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("Отпуск 2024");
        std::fs::create_dir(&dir).unwrap();
        let jpg = make(&dir, "фото é.jpg", &["-q:v", "2"]);
        let png = make(&dir, "фото é.png", &[]);
        let gif = make(&dir, "фото é.gif", &[]);
        let tif = make(&dir, "фото é.tif", &["-compression_algo", "raw"]);
        let heic = dir.join("фото é.heic");
        {
            // Made with the real paths outside the hook (heif-enc here is
            // the Linux build, which reads UTF-8 argv).
            let ok = std::process::Command::new(HEIF_ENC.locate().unwrap())
                .args(["-q", "90"])
                .arg(&png)
                .arg("-o")
                .arg(&heic)
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok);
        }
        let lossy = Settings { mode: Mode::Lossy { quality: 70 }, ..Settings::default() };
        let lossless = Settings { mode: Mode::Lossless, ..Settings::default() };
        let cases: Vec<(&str, Box<dyn Compressor>, &PathBuf, &Settings)> = vec![
            ("jpeg lossless (jpegtran)", Box::new(super::jpeg::JpegAdapter), &jpg, &lossless),
            ("jpeg lossy (djpeg + cjpeg)", Box::new(super::jpeg::JpegAdapter), &jpg, &lossy),
            ("png lossy (pngquant)", Box::new(super::png::PngAdapter), &png, &lossy),
            ("gif (gifsicle)", Box::new(super::gif::GifAdapter), &gif, &lossy),
            ("tiff (tiffcp)", Box::new(super::bmp_tiff::BmpTiffAdapter), &tif, &lossless),
            ("heic (heif-dec + heif-enc)", Box::new(super::heic::HeicAdapter), &heic, &lossy),
        ];
        SIMULATE_WINDOWS.with(|c| c.set(true));
        for (what, adapter, input, s) in cases {
            let name = input.file_name().unwrap().to_string_lossy();
            let out = dir.join(format!(".{name}.squeeze-tmp-1-{}.{}", what.len(), input.extension().unwrap().to_string_lossy()));
            std::fs::write(&out, b"").unwrap();
            let (r, runs) = tool::record::runs(|| adapter.compress(input, &out, s));
            r.unwrap_or_else(|e| panic!("{what}: {e:?}"));
            assert!(std::fs::metadata(&out).unwrap().len() > 0, "{what}: no output");
            check(&runs, what);
        }
        let (r, runs) = tool::record::runs(|| crate::pipeline::heif_png(&heic, &dir.join(".view-фото")));
        let png_view = r.unwrap().expect("decodes");
        assert!(png_view.starts_with(dir.join(".view-фото")) && png_view.is_file(), "{png_view:?}");
        check(&runs, "pipeline heif_png");
        SIMULATE_WINDOWS.with(|c| c.set(false));
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains("squeeze-") && !n.contains("squeeze-tmp-1-"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }
}
