//! Plain (ASCII) paths for the C command-line tools on Windows.
//!
//! cjpeg, djpeg, jpegtran, pngquant, tiffcp, heif-enc and heif-dec
//! read their arguments through the C runtime's `main(argc, argv)`. On
//! Windows that `argv` is converted to the ANSI code page, so a path with a
//! character outside it (a Cyrillic folder on a Western system, an emoji, a
//! user name with an accent on some code pages) reaches the tool as `?` and
//! cannot be opened. ffmpeg, ffprobe, oxipng, cwebp and exiftool (with its
//! UTF-8 argument file) are not affected.
//!
//! So on Windows, when a path the tool must open is not plain ASCII (or is
//! long enough to need the `\\?\` form), the file is copied into a short
//! per-job folder under an ASCII-only work root, the tool works there, and
//! the result is moved back with Rust's own (Unicode) file functions. The
//! work root is chosen at startup ([`init_work_root`]): the app's data
//! folder if its path is plain, else the temp folder, else a shared
//! `%ProgramData%\Squeeze\work`. If none is plain, such files are skipped as
//! unsupported with a clear reason, never failed. On Linux and macOS (UTF-8
//! `argv`) nothing is copied.
//!
//! The decision ([`needs_staging`], [`choose_work_root`]) takes the platform
//! as a parameter so it is unit-tested on Linux.

use crate::{Error, Result, SkipReason};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

/// Longest path handed to a C tool as is on Windows; longer ones need the
/// `\\?\` form, which not every C runtime call accepts.
const MAX_PLAIN_PATH: usize = 240;

/// Prefix of the per-job folders under the work root: `sq-<pid>-<n>`.
pub const JOB_PREFIX: &str = "sq-";

/// Whether a path must be staged before a C tool can open it. `windows` is
/// the platform (a parameter so the Windows rule is testable anywhere).
pub fn needs_staging(path: &Path, windows: bool) -> bool {
    windows && path.as_os_str().to_str().is_none_or(|s| !s.is_ascii() || s.len() > MAX_PLAIN_PATH)
}

/// The first candidate that is absolute, needs no staging itself (on the
/// given platform) and can be created and written to. Short paths are best:
/// each job adds `sq-<pid>-<n>\out.ext` (about 30 characters).
pub fn choose_work_root(candidates: &[PathBuf], windows: bool) -> Option<PathBuf> {
    candidates.iter().find_map(|c| {
        if !c.is_absolute() || needs_staging(&c.join("sq-4294967295-18446744073709551615").join("out.jpeg"), windows) {
            return None;
        }
        std::fs::create_dir_all(c).ok()?;
        let probe = c.join(format!(".probe-{}", std::process::id()));
        std::fs::write(&probe, b"x").ok()?;
        let _ = std::fs::remove_file(&probe);
        Some(c.clone())
    })
}

static CANDIDATES: OnceLock<Vec<PathBuf>> = OnceLock::new();
static WORK_ROOT: OnceLock<Option<PathBuf>> = OnceLock::new();

/// The default candidates: the temp folder, then `%ProgramData%\Squeeze\work`
/// (shared by the users of the PC; used only when the user's own folders
/// have non-ASCII paths). The folders keep the old project name, so jobs left
/// by a crashed earlier version are still cleaned up.
pub fn default_candidates() -> Vec<PathBuf> {
    let mut v = vec![std::env::temp_dir().join("squeeze-work")];
    if let Some(pd) = std::env::var_os("ProgramData") {
        v.push(PathBuf::from(pd).join("Squeeze").join("work"));
    }
    v
}

/// Sets the work-root candidates (the first call wins). On Windows the
/// root is chosen now and job folders left by crashed runs are removed;
/// elsewhere nothing is created unless a path ever needs staging.
pub fn init_work_root(candidates: &[PathBuf]) {
    let _ = CANDIDATES.set(candidates.to_vec());
    if windows() {
        work_root();
    }
}

fn work_root() -> Option<&'static Path> {
    WORK_ROOT
        .get_or_init(|| {
            let candidates = CANDIDATES.get().cloned().unwrap_or_else(default_candidates);
            let root = choose_work_root(&candidates, windows());
            if let Some(r) = &root {
                remove_orphan_jobs(r);
            }
            root
        })
        .as_deref()
}

#[cfg(test)]
thread_local! {
    /// Test hook: apply the Windows rule on this thread (staging is correct,
    /// only slower, on any platform).
    pub(crate) static SIMULATE_WINDOWS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn windows() -> bool {
    #[cfg(test)]
    if SIMULATE_WINDOWS.with(|c| c.get()) {
        return true;
    }
    cfg!(windows)
}

/// The pid of a job folder name `sq-<pid>-<n>`.
fn job_pid(name: &str) -> Option<u32> {
    let (pid, n) = name.strip_prefix(JOB_PREFIX)?.split_once('-')?;
    let digits = |s: &str| !s.is_empty() && s.len() <= 20 && s.bytes().all(|b| b.is_ascii_digit());
    (digits(pid) && digits(n)).then(|| pid.parse().ok()).flatten()
}

/// Removes `sq-<pid>-<n>` folders under `root` whose process is gone.
pub fn remove_orphan_jobs(root: &Path) -> Vec<PathBuf> {
    let me = std::process::id();
    let mut removed = Vec::new();
    let Ok(rd) = std::fs::read_dir(root) else { return removed };
    for e in rd.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(job_pid) else { continue };
        if pid == me || crate::scheduler::process_alive(pid) {
            continue;
        }
        let p = e.path();
        if std::fs::symlink_metadata(&p).is_ok_and(|m| m.is_dir()) && std::fs::remove_dir_all(&p).is_ok() {
            removed.push(p);
        }
    }
    removed
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// A per-job folder under the work root, removed on drop.
pub(crate) struct JobDir(PathBuf);

impl JobDir {
    fn create() -> Result<JobDir> {
        let root = work_root().ok_or_else(|| {
            Error::skip(
                SkipReason::Unsupported,
                "its path has characters the image tools cannot open on Windows, and no temporary folder with a plain (ASCII) path is available",
            )
        })?;
        let dir = root.join(format!("{JOB_PREFIX}{}-{}", std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir)?;
        Ok(JobDir(dir))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for JobDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `.ext` if the extension is plain ASCII alphanumerics, else empty.
fn plain_ext(p: &Path) -> String {
    match p.extension().and_then(|e| e.to_str()) {
        Some(e) if !e.is_empty() && e.len() <= 8 && e.bytes().all(|b| b.is_ascii_alphanumeric()) => format!(".{e}"),
        _ => String::new(),
    }
}

/// Moves `from` onto `to` (replacing it); copies when a rename is not
/// possible (another volume).
fn move_file(from: &Path, to: &Path) -> std::io::Result<()> {
    if std::fs::rename(from, to).is_ok() {
        return Ok(());
    }
    std::fs::copy(from, to)?;
    std::fs::remove_file(from)
}

/// An input file as a C tool may open it, plus a folder it may write into.
pub(crate) struct Staging {
    input: PathBuf,
    job: Option<JobDir>,
}

impl Staging {
    /// Stages `input` if it, or `out_dir` (where outputs go), needs it.
    pub fn new(input: &Path, out_dir: &Path) -> Result<Staging> {
        let w = windows();
        if !needs_staging(input, w) && !needs_staging(&out_dir.join("decoded-99.png"), w) {
            return Ok(Staging { input: input.to_path_buf(), job: None });
        }
        let job = JobDir::create()?;
        let staged = job.path().join(format!("in{}", plain_ext(input)));
        std::fs::copy(input, &staged)?;
        Ok(Staging { input: staged, job: Some(job) })
    }

    /// The input path to give the tool.
    pub fn input(&self) -> &Path {
        &self.input
    }

    /// Where the tool should write: the job folder when staged, else `dir`.
    pub fn out_dir<'a>(&'a self, dir: &'a Path) -> &'a Path {
        self.job.as_ref().map_or(dir, |j| j.path())
    }

    pub fn is_staged(&self) -> bool {
        self.job.is_some()
    }
}

/// Runs an adapter body `f(input, output)` with paths a C tool can open:
/// unchanged when no staging is needed, else a copy of `input` and an
/// output inside a job folder, whose result is then moved onto `output`.
pub(crate) fn with_tool_paths<T>(input: &Path, output: &Path, f: impl FnOnce(&Path, &Path) -> Result<T>) -> Result<T> {
    let out_dir = output.parent().unwrap_or(Path::new("."));
    let st = Staging::new(input, out_dir)?;
    if !st.is_staged() {
        return f(input, output);
    }
    let staged_out = st.out_dir(out_dir).join(format!("out{}", plain_ext(output)));
    let r = f(st.input(), &staged_out)?;
    move_file(&staged_out, output)?;
    Ok(r)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_non_ascii_or_long_paths_on_windows_are_staged() {
        let ru = Path::new("/tmp/Отпуск 2024/фото é.jpg");
        assert!(needs_staging(ru, true));
        assert!(!needs_staging(ru, false), "UTF-8 argv elsewhere: fast path unchanged");
        assert!(!needs_staging(Path::new(r"C:\Photos\Holiday 2024\IMG_0001.JPG"), true));
        assert!(needs_staging(Path::new(r"C:\Users\Zoë\Pictures\a.jpg"), true));
        let long = format!(r"C:\{}\a.jpg", "x".repeat(250));
        assert!(needs_staging(Path::new(&long), true));
        assert!(!needs_staging(Path::new(&long), false));
    }

    #[test]
    fn the_work_root_is_the_first_plain_writable_candidate() {
        let t = tempfile::tempdir().unwrap();
        let ru = t.path().join("Данные").join("work");
        let plain = t.path().join("plain").join("work");
        let got = choose_work_root(&[PathBuf::from("relative"), ru.clone(), plain.clone()], true);
        assert_eq!(got, Some(plain.clone()), "relative and non-ASCII candidates are passed over");
        assert!(plain.is_dir());
        assert_eq!(choose_work_root(std::slice::from_ref(&ru), false), Some(ru.clone()), "elsewhere the data dir is fine");
        assert_eq!(choose_work_root(&[t.path().join("Ünïcode")], true), None);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let ro = t.path().join("ro");
            std::fs::create_dir(&ro).unwrap();
            std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o500)).unwrap();
            let writable = std::fs::write(ro.join("p"), b"").is_ok(); // root ignores modes
            assert_eq!(choose_work_root(&[ro.join("w")], true).is_some(), writable);
            std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
    }

    #[test]
    fn job_folder_names_and_orphans() {
        assert_eq!(job_pid("sq-12-3"), Some(12));
        for bad in ["sq-12", "sq--3", "sq-1x-3", "xsq-1-2", "sq-1-2.zip", "sq-1-2-3"] {
            assert_eq!(job_pid(bad), None, "{bad}");
        }
        let t = tempfile::tempdir().unwrap();
        let dead = t.path().join("sq-4000000-1");
        let mine = t.path().join(format!("sq-{}-1", std::process::id()));
        let other = t.path().join("keep-me");
        for d in [&dead, &mine, &other] {
            std::fs::create_dir(d).unwrap();
            std::fs::write(d.join("in.jpg"), b"x").unwrap();
        }
        assert_eq!(remove_orphan_jobs(t.path()), vec![dead.clone()]);
        assert!(!dead.exists() && mine.is_dir() && other.is_dir());
    }

    #[test]
    fn staging_copies_in_and_moves_the_result_back() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("Отпуск 2024");
        std::fs::create_dir(&dir).unwrap();
        let input = dir.join("фото é.jpg");
        let output = dir.join(".фото é.squeeze-tmp-1-1.jpg");
        std::fs::write(&input, b"original").unwrap();
        std::fs::write(&output, b"").unwrap();
        SIMULATE_WINDOWS.with(|c| c.set(true));
        let seen = with_tool_paths(&input, &output, |i, o| {
            assert!(i.to_str().unwrap().is_ascii() && o.to_str().unwrap().is_ascii(), "{i:?} {o:?}");
            assert_eq!(std::fs::read(i).unwrap(), b"original");
            std::fs::write(o, b"result").unwrap();
            Ok(i.parent().unwrap().to_path_buf())
        });
        let job = seen.unwrap();
        assert_eq!(std::fs::read(&output).unwrap(), b"result");
        assert_eq!(std::fs::read(&input).unwrap(), b"original");
        assert!(!job.exists(), "job folder removed");
        // A failing body leaves the output alone and still cleans up.
        let r: Result<PathBuf> = with_tool_paths(&input, &output, |i, _| {
            let _ = i;
            Err(Error::Tool("boom".into()))
        });
        assert!(r.is_err());
        assert_eq!(std::fs::read(&output).unwrap(), b"result");
        SIMULATE_WINDOWS.with(|c| c.set(false));
        // Fast path (plain names): the body sees the original paths.
        let (input, output) = (t.path().join("in.jpg"), t.path().join("out.jpg"));
        with_tool_paths(&input, &output, |i, o| {
            assert_eq!((i, o), (input.as_path(), output.as_path()));
            Ok(())
        })
        .unwrap();
    }
}
