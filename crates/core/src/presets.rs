//! Last-used settings, stored as plain JSON.
use crate::{Error, Result, Settings};
use std::{
    fs,
    io::Write,
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
fn invalid(msg: String) -> Error {
    Error::Io(std::io::Error::new(std::io::ErrorKind::InvalidInput, msg))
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
