//! The `Compressor` plug-in trait and the registry that selects one.

use crate::{Mode, Result, Settings};
use std::path::Path;

/// Human-facing description of one compression technique.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TechniqueInfo {
    pub id: &'static str,
    pub label: &'static str,
    pub kinds: Vec<&'static str>,
    pub why: &'static str,
    pub why_not: &'static str,
    pub risk: &'static str,
    pub typical_savings: &'static str,
    pub lossy: bool,
}

pub trait Compressor: Send + Sync {
    fn id(&self) -> &'static str;
    /// `ext` is lower-case without a leading dot.
    fn supports(&self, ext: &str, mode: &Mode) -> bool;
    fn techniques(&self) -> Vec<TechniqueInfo>;
    fn compress(&self, input: &Path, output: &Path, s: &Settings) -> Result<()>;
    /// Extra exiftool arguments the pipeline adds after `-all:all` when it
    /// copies the original's metadata onto this compressor's output (e.g.
    /// `-Orientation#=1` when the pixels were already rotated).
    fn metadata_extra_args(&self) -> &'static [&'static str] {
        &[]
    }
}

#[derive(Default)]
pub struct Registry {
    compressors: Vec<Box<dyn Compressor>>,
}

/// Normalises an extension: strips a leading dot, lower-cases.
fn norm_ext(ext: &str) -> String {
    ext.strip_prefix('.').unwrap_or(ext).to_lowercase()
}

/// A compressor is enabled when `enabled_techniques` is empty (all on) or
/// names the compressor id or any of its technique ids.
fn enabled(c: &dyn Compressor, s: &Settings) -> bool {
    s.enabled_techniques.is_empty()
        || s.enabled_techniques.iter().any(|t| {
            t == c.id() || c.techniques().iter().any(|ti| ti.id == t.as_str())
        })
}

impl Registry {
    pub fn register(&mut self, c: Box<dyn Compressor>) {
        self.compressors.push(c);
    }

    /// First registered, enabled compressor supporting this extension and mode.
    pub fn for_file(&self, ext: &str, s: &Settings) -> Option<&dyn Compressor> {
        let ext = norm_ext(ext);
        self.compressors
            .iter()
            .find(|c| enabled(c.as_ref(), s) && c.supports(&ext, &s.mode))
            .map(|c| c.as_ref())
    }

    pub fn all_techniques(&self) -> Vec<TechniqueInfo> {
        self.compressors.iter().flat_map(|c| c.techniques()).collect()
    }
}
