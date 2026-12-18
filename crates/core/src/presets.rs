//! Last-used settings and named presets, stored as plain JSON.
use crate::{Error, Mode, Result, Settings};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

const BUILTINS: [&str; 3] = ["safe", "balanced", "max"];
static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
const MAX_NAME: usize = 64;

fn invalid(msg: String) -> Error {
    Error::Io(std::io::Error::new(std::io::ErrorKind::InvalidInput, msg))
}

fn builtin(name: &str) -> Option<Settings> {
    let d = Settings::default();
    match name {
        "safe" => Some(Settings { mode: Mode::Lossless, strip_metadata: false, min_gain_pct: 5.0, backup: true, ..d }),
        // The quality check follows the mode automatically (None).
        "balanced" => Some(Settings { mode: Mode::VisuallyLossless, quality_threshold: None, ..d }),
        "max" => Some(Settings {
            mode: Mode::Lossy { quality: 60 },
            quality_threshold: None,
            video_codec_upgrade: true,
            ..d
        }),
        _ => None,
    }
}

fn is_builtin(name: &str) -> bool {
    BUILTINS.iter().any(|b| same_name(b, name))
}

/// Preset names compare case-insensitively, also outside ASCII (as NTFS
/// does: "Café" and "CAFÉ" are one file there).
fn same_name(a: &str, b: &str) -> bool {
    a == b || a.to_lowercase() == b.to_lowercase()
}

fn is_reserved(name: &str) -> bool {
    let u = name.to_uppercase();
    if matches!(u.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    // COM1-9 / LPT1-9, and with superscript digits (also reserved by Windows).
    let mut chars = u.chars();
    let head: String = chars.by_ref().take(3).collect();
    let rest: Vec<char> = chars.collect();
    (head == "COM" || head == "LPT") && rest.len() == 1 && matches!(rest[0], '1'..='9' | '¹' | '²' | '³')
}

/// Letters and digits of any script, combining accents (a name typed in
/// decomposed form), space, `_` and `-`. Everything else (path separators,
/// dots, `:*?"<>|`, controls, emoji) is dropped.
fn allowed(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, ' ' | '_' | '-' | '\u{0300}'..='\u{036F}')
}

/// Longest file stem in bytes: `<stem>.json` must fit the 255-byte name
/// limit of Linux/macOS file systems (NTFS counts 255 UTF-16 units).
const MAX_NAME_BYTES: usize = 200;

/// Keep [`allowed`] characters, at most 64 of them and 200 bytes, trimmed;
/// reject empty and Windows reserved device names.
fn sanitize(name: &str) -> Result<String> {
    let mut kept = String::new();
    for c in name.chars().filter(|&c| allowed(c)).take(MAX_NAME) {
        if kept.len() + c.len_utf8() > MAX_NAME_BYTES {
            break;
        }
        kept.push(c);
    }
    let s = kept.trim().to_string();
    if s.is_empty() || s.chars().all(|c| matches!(c, '\u{0300}'..='\u{036F}' | '_' | '-')) {
        return Err(invalid(format!("invalid preset name: {name:?}")));
    }
    if is_reserved(&s) {
        return Err(invalid(format!("reserved preset name: {s}")));
    }
    Ok(s)
}

fn presets_dir(dir: &Path) -> PathBuf {
    dir.join("presets")
}

fn preset_path(dir: &Path, name: &str) -> Result<PathBuf> {
    Ok(presets_dir(dir).join(format!("{}.json", sanitize(name)?)))
}

/// Write to a temp file in the same directory, then rename over the target.
fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().expect("path has parent");
    fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(
        ".{}.{}.{}.tmp",
        path.file_name().unwrap().to_string_lossy(),
        std::process::id(),
        TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let res = (|| -> std::io::Result<()> {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    Ok(res?)
}

fn write_settings(path: &Path, s: &Settings) -> Result<()> {
    let json = serde_json::to_vec_pretty(s).map_err(|e| invalid(e.to_string()))?;
    atomic_write(path, &json)
}

/// Last-used settings; missing or corrupt file gives the defaults.
pub fn load_last(dir: &Path) -> Settings {
    fs::read(dir.join("last.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

pub fn save_last(dir: &Path, s: &Settings) -> Result<()> {
    write_settings(&dir.join("last.json"), s)
}

/// All entries in `presets/` whose stem equals `clean` ignoring case,
/// as (file name, path). More than one only occurs on case-sensitive
/// filesystems or with duplicates from sync/older versions.
fn matching_entries(dir: &Path, clean: &str) -> Vec<(String, PathBuf)> {
    fs::read_dir(presets_dir(dir))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) != Some("json") {
                return None;
            }
            let stem = p.file_stem()?.to_str()?;
            same_name(stem, clean).then(|| (e.file_name().to_string_lossy().into_owned(), p))
        })
        .collect()
}

/// Which duplicate entries to delete after saving `keep_exact`. With a single
/// matching entry (the case-insensitive-filesystem case, where it is the file
/// just written) nothing is removed; casing there is best-effort.
fn entries_to_remove(entries: &[String], keep_exact: &str) -> Vec<String> {
    if entries.len() < 2 {
        return Vec::new();
    }
    entries.iter().filter(|n| n.as_str() != keep_exact).cloned().collect()
}

/// Exact-case match if present, else the most recently modified match.
fn resolve(dir: &Path, clean: &str) -> Option<PathBuf> {
    let mut m = matching_entries(dir, clean);
    let exact = format!("{clean}.json");
    if let Some(i) = m.iter().position(|(n, _)| *n == exact) {
        return Some(m.swap_remove(i).1);
    }
    m.into_iter()
        .max_by_key(|(_, p)| fs::metadata(p).and_then(|md| md.modified()).ok())
        .map(|(_, p)| p)
}

/// Built-ins first (safe, balanced, max), then user presets sorted.
/// Only names that `load_preset` can resolve are listed.
pub fn list_presets(dir: &Path) -> Vec<String> {
    let mut user: Vec<String> = fs::read_dir(presets_dir(dir))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            if p.extension()?.to_str()? != "json" {
                return None;
            }
            let name = p.file_stem()?.to_str()?.to_string();
            if sanitize(&name).ok().as_deref() != Some(name.as_str()) {
                return None;
            }
            let ok = fs::read(&p).ok().and_then(|b| serde_json::from_slice::<Settings>(&b).ok());
            ok.map(|_| name)
        })
        .filter(|n| !is_builtin(n))
        .collect();
    user.sort();
    BUILTINS.iter().map(|s| s.to_string()).chain(user).collect()
}

/// Names are case-insensitive: saving over an existing name replaces it and
/// the newest casing wins.
pub fn save_preset(dir: &Path, name: &str, s: &Settings) -> Result<()> {
    let clean = sanitize(name)?;
    if is_builtin(&clean) {
        return Err(invalid(format!("cannot overwrite built-in preset: {clean}")));
    }
    let path = preset_path(dir, &clean)?;
    write_settings(&path, s)?;
    let matches = matching_entries(dir, &clean);
    let names: Vec<String> = matches.iter().map(|(n, _)| n.clone()).collect();
    for n in entries_to_remove(&names, &format!("{clean}.json")) {
        let _ = fs::remove_file(presets_dir(dir).join(n));
    }
    Ok(())
}

pub fn load_preset(dir: &Path, name: &str) -> Result<Settings> {
    let clean = sanitize(name)?;
    if let Some(s) = builtin(&clean.to_lowercase()) {
        return Ok(s);
    }
    let path = resolve(dir, &clean).ok_or_else(|| invalid(format!("no such preset: {clean}")))?;
    let bytes = fs::read(path)?;
    serde_json::from_slice(&bytes).map_err(|e| invalid(format!("corrupt preset {name:?}: {e}")))
}

/// Deleting a preset that does not exist is an error.
pub fn delete_preset(dir: &Path, name: &str) -> Result<()> {
    let clean = sanitize(name)?;
    if is_builtin(&clean) {
        return Err(invalid(format!("cannot delete built-in preset: {clean}")));
    }
    let matches = matching_entries(dir, &clean);
    if matches.is_empty() {
        return Err(invalid(format!("no such preset: {clean}")));
    }
    for (_, p) in matches {
        fs::remove_file(p)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::entries_to_remove;

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn single_entry_never_removed() {
        assert!(entries_to_remove(&v(&["My Preset.json"]), "my preset.json").is_empty());
    }

    #[test]
    fn duplicate_removed_keeping_exact() {
        assert_eq!(
            entries_to_remove(&v(&["My Preset.json", "my preset.json"]), "my preset.json"),
            v(&["My Preset.json"])
        );
    }

    #[test]
    fn three_variants() {
        let mut r = entries_to_remove(&v(&["A b.json", "a B.json", "a b.json"]), "a b.json");
        r.sort();
        assert_eq!(r, v(&["A b.json", "a B.json"]));
    }

    #[test]
    fn no_exact_among_duplicates_removes_all() {
        assert_eq!(entries_to_remove(&v(&["A.json", "a.json"]), "A.json").len(), 1);
    }
}
