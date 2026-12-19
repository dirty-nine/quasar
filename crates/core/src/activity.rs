//! What long step is running right now, for a progress line in the app.
//! Videos take minutes each, so counting finished files alone looks frozen.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

struct Entry {
    id: u64,
    label: &'static str,
    /// ffmpeg `-progress` file and the length of the input in seconds.
    progress: Option<(PathBuf, f64)>,
}

static NEXT: AtomicU64 = AtomicU64::new(0);
static NOW: Mutex<Vec<Entry>> = Mutex::new(Vec::new());

/// Listed while it is alive.
pub struct Guard(u64);

impl Guard {
    pub fn new(label: &'static str) -> Guard {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        NOW.lock().unwrap_or_else(|e| e.into_inner()).push(Entry { id, label, progress: None });
        Guard(id)
    }

    /// Like [`Guard::new`], with a file for ffmpeg to report into.
    pub fn with_progress(label: &'static str, seconds: f64) -> (Guard, PathBuf) {
        let g = Guard::new(label);
        let file = std::env::temp_dir().join(format!("quasar-progress-{}-{}.txt", std::process::id(), g.0));
        let mut now = NOW.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(e) = now.iter_mut().find(|e| e.id == g.0) {
            e.progress = Some((file.clone(), seconds));
        }
        drop(now);
        (g, file)
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        let mut now = NOW.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = now.iter().position(|e| e.id == self.0) {
            if let Some((file, _)) = now.remove(i).progress {
                let _ = std::fs::remove_file(file);
            }
        }
    }
}

/// The oldest running step and, when known, how far it is (0..=99).
pub fn current() -> Option<(&'static str, Option<u8>)> {
    let now = NOW.lock().unwrap_or_else(|e| e.into_inner());
    let e = now.first()?;
    let percent = e.progress.as_ref().and_then(|(file, seconds)| percent_of(file, *seconds));
    Some((e.label, percent))
}

fn percent_of(file: &Path, seconds: f64) -> Option<u8> {
    let text = std::fs::read_to_string(file).ok()?;
    percent(&text, seconds)
}

/// Reads the last `out_time_us=` of ffmpeg's `-progress` output.
fn percent(text: &str, seconds: f64) -> Option<u8> {
    let us: f64 = text.lines().rev().find_map(|l| l.strip_prefix("out_time_us=")?.trim().parse().ok())?;
    (seconds > 0.0).then(|| (us / 1e4 / seconds).clamp(0.0, 99.0) as u8)
}

#[cfg(test)]
mod tests {
    #[test]
    fn percent_comes_from_the_last_report() {
        let t = "out_time_us=1000000\nprogress=continue\nout_time_us=5000000\nprogress=continue\n";
        assert_eq!(super::percent(t, 20.0), Some(25));
        assert_eq!(super::percent("out_time_us=N/A\n", 20.0), None);
        assert_eq!(super::percent(t, 0.0), None);
    }
}
