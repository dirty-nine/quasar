use serde::{Deserialize, Serialize};
use std::{path::PathBuf, time::SystemTime};

pub type GroupId = u64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FileKind {
    Image,
    Video,
    Sidecar,
    Raw,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    pub path: PathBuf,
    pub kind: FileKind,
    pub ext: String,
    pub size: u64,
    pub mtime: SystemTime,
    pub group: Option<GroupId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Mode {
    Lossless,
    VisuallyLossless,
    Lossy { quality: u8 },
}

/// `serde(default)`: fields missing from older files take their default.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub images: bool,
    pub videos: bool,
    pub recursive: bool,
    pub mode: Mode,
    pub min_gain_pct: f32,
    /// SSIM a lossy copy must reach. `None` (the default, JSON `null`) =
    /// automatic: 0.98 for Visually lossless, following the slider for
    /// Lossy (`quality::effective_threshold`). A number is the user's own
    /// choice, clamped to 0.80..=1.0 when applied.
    pub quality_threshold: Option<f32>,
    pub backup: bool,
    pub strip_metadata: bool,
    pub video_codec_upgrade: bool,
    pub include_raw: bool,
    pub enabled_techniques: Vec<String>,
    /// Re-encode HEIC/HEIF files even when that drops their HDR gain map,
    /// depth map or other auxiliary images. Off by default: such files are
    /// skipped (`SkipReason::HasAuxiliaryImages`).
    pub heic_drop_auxiliary: bool,
    /// "Quick": no comparison with the original at all.
    pub quick: bool,
    /// Set by the pipeline on the lossless retry after a failed quality check.
    #[serde(skip)]
    pub retry: bool,
}

impl Settings {
    /// True if a technique may run. An empty `enabled_techniques` enables
    /// everything; otherwise the technique id or its compressor id (the part
    /// before the first '.') must be listed.
    pub fn technique_enabled(&self, id: &str) -> bool {
        self.enabled_techniques.is_empty()
            || self.enabled_techniques.iter().any(|t| t == id || Some(t.as_str()) == id.split('.').next())
    }
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            images: true,
            videos: true,
            recursive: true,
            mode: Mode::VisuallyLossless,
            quick: false,
            retry: false,
            min_gain_pct: 5.0,
            quality_threshold: None,
            backup: true,
            strip_metadata: false,
            video_codec_upgrade: false,
            include_raw: false,
            enabled_techniques: Vec::new(),
            heic_drop_auxiliary: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SkipReason {
    NotSmaller,
    QualityBelowThreshold,
    Unsupported,
    Corrupt,
    Locked,
    ReadOnly,
    /// The run was cancelled (or stopped) while this file was in progress;
    /// the original is untouched and the file is processed again on resume.
    Cancelled,
    /// A HEIC/HEIF with an HDR gain map, depth map or other auxiliary image
    /// that re-encoding would drop (or whose structure could not be read),
    /// while `Settings::heic_drop_auxiliary` is off.
    HasAuxiliaryImages,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Outcome {
    Replaced { before: u64, after: u64 },
    Skipped(SkipReason),
    Failed(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_roundtrip_json() {
        let s = Settings::default();
        let j = serde_json::to_string(&s).unwrap();
        assert_eq!(serde_json::from_str::<Settings>(&j).unwrap(), s);
    }

    #[test]
    fn settings_default_matches_spec() {
        let s = Settings::default();
        assert!(s.backup);
        assert_eq!(s.min_gain_pct, 5.0);
        assert_eq!(s.mode, Mode::VisuallyLossless);
        assert!(!s.video_codec_upgrade);
    }
}
