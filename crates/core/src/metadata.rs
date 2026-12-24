//! Metadata and timestamp preservation for rewritten files.

use crate::adapters::{abs, run_checked};
use crate::Result;
use std::ffi::OsString;
use std::path::Path;
use std::io::Write;

/// Copies all metadata tags from `from` onto `to` (EXIF, ICC, orientation,
/// XMP, ...; `-all:all` alone skips the ICC profile, so it is added explicitly). With `strip_gps`, GPS location is then removed from `to`
/// (and only GPS; every other tag stays).
pub fn copy_metadata(from: &Path, to: &Path, strip_gps: bool) -> Result<()> {
    copy_metadata_with(from, to, strip_gps, &[])
}

/// As [`copy_metadata`], with extra exiftool arguments (e.g. `-ICC_Profile`
/// or `-Orientation#=1`) added after `-all:all`.
pub fn copy_metadata_with(from: &Path, to: &Path, strip_gps: bool, extra: &[&str]) -> Result<()> {
    copy_metadata_via(from, to, strip_gps, extra, cfg!(windows))
}

fn copy_metadata_via(from: &Path, to: &Path, strip_gps: bool, extra: &[&str], via_argfile: bool) -> Result<()> {
    let mut a: Vec<OsString> =
        vec!["-TagsFromFile".into(), abs(from).into(), "-all:all".into(), "-ICC_Profile".into()];
    a.extend(extra.iter().map(OsString::from));
    if strip_gps {
        a.extend(
            ["-gps:all=", "-xmp:gps*=", "-xmp-exif:gps*=", "-quicktime:gps*=", "-userdata:gps*=", "-keys:gps*="]
                .map(OsString::from),
        );
    }
    a.push("-overwrite_original".into());
    a.push(abs(to).into());
    run_exiftool(&a, via_argfile)
}

/// Runs exiftool with `args`. With `via_argfile` (always on Windows) the
/// arguments go through a UTF-8 argument file read with
/// `-charset filename=utf8`, see [`exiftool_invocation`].
fn run_exiftool(args: &[OsString], via_argfile: bool) -> Result<()> {
    if !via_argfile {
        return run_checked(&crate::tool::EXIFTOOL, args).map(|_| ());
    }
    // Removed when `file` drops (also on error and panic).
    let mut file = new_argfile()?;
    let inv = exiftool_invocation(args, true, file.path())?;
    if let Some(text) = &inv.argfile {
        file.write_all(text.as_bytes())?;
        file.flush()?;
    }
    run_checked(&crate::tool::EXIFTOOL, &inv.argv).map(|_| ())
}

/// A new, empty argument file in the temp directory: created exclusively
/// (fails rather than opening a file someone else planted), with a random
/// name (not guessable from the pid), readable only by this user on Unix
/// (in the per-user %TEMP% on Windows), deleted when the handle drops.
/// exiftool can read it while the handle is open (tempfile opens it shared
/// on Windows).
fn new_argfile() -> std::io::Result<tempfile::NamedTempFile> {
    new_argfile_in(&std::env::temp_dir())
}

fn new_argfile_in(dir: &Path) -> std::io::Result<tempfile::NamedTempFile> {
    tempfile::Builder::new().prefix("squeeze-exiftool-").suffix(".args").rand_bytes(16).tempfile_in(dir)
}

#[cfg(test)]
fn create_argfile(dir: &Path, text: &str) -> std::io::Result<tempfile::NamedTempFile> {
    let mut f = new_argfile_in(dir)?;
    f.write_all(text.as_bytes())?;
    f.flush()?;
    Ok(f)
}

/// How exiftool is started: its command line and, when used, the content
/// of the argument file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExiftoolInvocation {
    pub argv: Vec<OsString>,
    pub argfile: Option<String>,
}

/// Builds the exiftool invocation for `args`.
///
/// Windows: exiftool is a Perl program that receives its command line in
/// the ANSI code page, so a file name with characters outside it (any
/// non-Latin name on a Western system, emoji, ...) would reach it mangled.
/// The documented fix is `-charset filename=utf8` with the file names in a
/// UTF-8 argument file (`-@ file`, one argument per line, not recoded by
/// Windows). So on Windows every argument goes into `argfile` and the
/// command line is only `-charset filename=utf8 -@ <argfile>`. Elsewhere
/// the arguments are passed unchanged.
///
/// Limits (argument-file format): an argument cannot contain a line break
/// (Windows names cannot either), and exiftool trims leading and trailing
/// spaces of each line; arguments are absolute paths or options, which
/// start with a drive letter or `-`. Names that are not valid Unicode are
/// refused with an error rather than passed mangled.
pub(crate) fn exiftool_invocation(args: &[OsString], windows: bool, argfile_path: &Path) -> Result<ExiftoolInvocation> {
    if !windows {
        return Ok(ExiftoolInvocation { argv: args.to_vec(), argfile: None });
    }
    let mut text = String::new();
    for a in args {
        let a = a.to_str().ok_or_else(|| {
            crate::Error::Tool(format!("exiftool: the name {} is not valid Unicode", a.to_string_lossy()))
        })?;
        if a.contains(['\n', '\r']) {
            return Err(crate::Error::Tool(format!("exiftool: argument with a line break: {a:?}")));
        }
        text.push_str(a);
        text.push('\n');
    }
    Ok(ExiftoolInvocation {
        argv: vec!["-charset".into(), "filename=utf8".into(), "-@".into(), argfile_path.into()],
        argfile: Some(text),
    })
}

/// Copies modification and access time (and creation time on Windows)
/// from `from` onto `to`.
pub fn copy_timestamps(from: &Path, to: &Path) -> Result<()> {
    let md = std::fs::metadata(from)?;
    let atime = filetime::FileTime::from_last_access_time(&md);
    let mtime = filetime::FileTime::from_last_modification_time(&md);
    filetime::set_file_times(to, atime, mtime)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileTimesExt;
        // Windows-only and untested on the Linux dev machine.
        if let Ok(created) = md.created() {
            let f = std::fs::OpenOptions::new().write(true).open(to)?;
            f.set_times(std::fs::FileTimes::new().set_created(created))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: &[&str]) -> Vec<OsString> {
        v.iter().map(OsString::from).collect()
    }

    #[test]
    fn windows_invocation_uses_utf8_argfile() {
        let a = args(&["-TagsFromFile", r"C:\Fotos\Été\北京 1.jpg", "-all:all", "-overwrite_original", r"C:\Fotos\Été\.北京 1.jpg.squeeze-1.jpg"]);
        let inv = exiftool_invocation(&a, true, Path::new(r"C:\Temp\x.args")).unwrap();
        assert_eq!(inv.argv, args(&["-charset", "filename=utf8", "-@", r"C:\Temp\x.args"]));
        assert_eq!(
            inv.argfile.as_deref(),
            Some("-TagsFromFile\nC:\\Fotos\\Été\\北京 1.jpg\n-all:all\n-overwrite_original\nC:\\Fotos\\Été\\.北京 1.jpg.squeeze-1.jpg\n")
        );
    }

    #[test]
    fn other_platforms_pass_arguments_unchanged() {
        let a = args(&["-TagsFromFile", "/p/é.jpg", "/p/t.jpg"]);
        let inv = exiftool_invocation(&a, false, Path::new("/tmp/x")).unwrap();
        assert_eq!(inv, ExiftoolInvocation { argv: a, argfile: None });
    }

    #[test]
    fn line_breaks_are_refused() {
        assert!(exiftool_invocation(&args(&["a\nb"]), true, Path::new("x")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn non_unicode_names_are_refused_on_the_argfile_path() {
        use std::os::unix::ffi::OsStringExt;
        let bad = OsString::from_vec(vec![b'a', 0xff]);
        assert!(exiftool_invocation(&[bad], true, Path::new("x")).is_err());
    }

    #[test]
    fn argfiles_get_unpredictable_exclusive_names_and_are_removed() {
        // A private directory, so the leftover check of the real-exiftool
        // test below never sees these.
        let d = tempfile::tempdir().unwrap();
        let a = create_argfile(d.path(), "-Artist=Zoë\n").unwrap();
        let b = create_argfile(d.path(), "x\n").unwrap();
        let (na, nb) = (a.path().to_path_buf(), b.path().to_path_buf());
        assert_ne!(na, nb);
        assert_eq!(na.parent().unwrap(), d.path());
        // Exclusive creation: an existing file of that name is never reused.
        assert!(std::fs::OpenOptions::new().write(true).create_new(true).open(&na).is_err());
        // The real one goes to the system temp directory.
        let real = new_argfile().unwrap();
        assert_eq!(real.path().parent().unwrap(), std::env::temp_dir());
        drop(real);
        let name = na.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("squeeze-exiftool-") && name.ends_with(".args"), "{name}");
        // Random part, not the (guessable) pid or a counter.
        assert!(!name.contains(&std::process::id().to_string()), "{name}");
        assert!(name.len() >= "squeeze-exiftool-".len() + 10 + ".args".len(), "{name}");
        assert_eq!(std::fs::read_to_string(&na).unwrap(), "-Artist=Zoë\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&na).unwrap().permissions().mode() & 0o077, 0, "owner-only");
        }
        drop((a, b));
        assert!(!na.exists() && !nb.exists(), "removed on drop");
    }

    #[test]
    fn argfile_mode_works_with_the_real_exiftool() {
        // The Windows code path, run here: tags really get copied between
        // non-ASCII names through the UTF-8 argument file.
        if crate::tool::EXIFTOOL.locate().is_err() {
            eprintln!("SKIPPED: required tool `exiftool` not found");
            return;
        }
        let started = std::time::SystemTime::now();
        let d = tempfile::tempdir().unwrap();
        let jpeg: &[u8] = &[
            0xFF, 0xD8, 0xFF, 0xDB, 0x00, 0x43, 0x00, 8, 6, 6, 7, 6, 5, 8, 7, 7, 7, 9, 9, 8, 10, 12, 20, 13, 12, 11,
            11, 12, 25, 18, 19, 15, 20, 29, 26, 31, 30, 29, 26, 28, 28, 32, 36, 46, 39, 32, 34, 44, 35, 28, 28, 40,
            55, 41, 44, 48, 49, 52, 52, 52, 31, 39, 57, 61, 56, 50, 60, 46, 51, 52, 50, 0xFF, 0xC0, 0x00, 0x0B, 0x08,
            0x00, 0x01, 0x00, 0x01, 0x01, 0x01, 0x11, 0x00, 0xFF, 0xC4, 0x00, 0x14, 0x00, 0x01, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0x08, 0xFF, 0xC4, 0x00, 0x14, 0x10, 0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 0, 0, 0x00, 0xFF, 0xDA, 0x00, 0x08, 0x01, 0x01, 0x00, 0x00, 0x3F, 0x00, 0xD2, 0xCF, 0x20, 0xFF,
            0xD9,
        ];
        let from = d.path().join("Été 北京.jpg");
        let to = d.path().join("ﬁlé ✓.jpg");
        std::fs::write(&from, jpeg).unwrap();
        std::fs::write(&to, jpeg).unwrap();
        let mut a = args(&["-overwrite_original", "-Artist=Zoë", "-GPSLatitude=1.5", "-GPSLatitudeRef=N"]);
        a.push(from.clone().into());
        run_exiftool(&a, true).unwrap();
        // The pipeline's copy, as it runs on Windows (GPS stripped here).
        copy_metadata_via(&from, &to, true, &[], true).unwrap();
        // A plain name to read back: exiftool cannot take this one on a command line.
        let plain = d.path().join("plain.jpg");
        std::fs::copy(&to, &plain).unwrap();
        let out = std::process::Command::new(crate::tool::EXIFTOOL.locate().unwrap())
            .args(["-charset", "utf8", "-s3", "-Artist", "-GPSLatitude"])
            .arg(&plain)
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "Zoë", "Artist copied, GPS stripped");
        // Argument files created since this test started must be gone. On
        // Windows other tests may be running exiftool through argfiles in
        // parallel: theirs disappear within moments, a leaked one does not.
        let leftovers = || -> Vec<_> {
            std::fs::read_dir(std::env::temp_dir())
                .unwrap()
                .filter_map(|e| e.ok())
                .filter(|e| e.file_name().to_string_lossy().starts_with("squeeze-exiftool-"))
                .filter(|e| e.metadata().is_ok_and(|m| m.modified().is_ok_and(|t| t >= started)))
                .map(|e| e.file_name())
                .collect()
        };
        let mut left = leftovers();
        for _ in 0..50 {
            if left.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
            left = leftovers();
        }
        assert!(left.is_empty(), "argument files are removed: {left:?}");
    }
}
