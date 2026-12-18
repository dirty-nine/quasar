//! GIF via `gifsicle`; all frames and timing are preserved.

use super::{abs, pick, quality, require_exists, run_checked, Staged};
use crate::compressor::{Compressor, TechniqueInfo};
use crate::{Mode, Result, Settings};

/// Which technique will run for these settings, or why none can.
pub fn technique_for(mode: &Mode, s: &Settings) -> Result<&'static str> {
    match quality(mode) {
        None => pick(s, "gif.gifsicle", None),
        Some(_) => pick(s, "gif.gifsicle_lossy", Some("gif.gifsicle")),
    }
}
use std::ffi::OsString;
use std::path::Path;

pub struct GifAdapter;

impl Compressor for GifAdapter {
    fn id(&self) -> &'static str {
        "gif"
    }

    fn supports(&self, ext: &str, _mode: &Mode) -> bool {
        ext == "gif"
    }

    fn techniques(&self) -> Vec<TechniqueInfo> {
        vec![
            TechniqueInfo {
                id: "gif.gifsicle",
                label: "GIF lossless optimise",
                kinds: vec!["image", "animation"],
                why: "Optimises frame differences and palettes; every frame stays pixel-identical.",
                why_not: "Little to gain on files that are already optimised.",
                risk: "None.",
                typical_savings: "5-30%",
                lossy: false,
            },
            TechniqueInfo {
                id: "gif.gifsicle_lossy",
                label: "GIF lossy optimise",
                kinds: vec!["image", "animation"],
                why: "Allows small colour errors between frames for much smaller animations.",
                why_not: "Adds noise/dithering; not reversible without the backup.",
                risk: "Low to medium depending on quality.",
                typical_savings: "30-60%",
                lossy: true,
            },
        ]
    }

    fn compress(&self, input: &Path, output: &Path, s: &Settings) -> Result<()> {
        let (input, output) = (&abs(input), &abs(output));
        require_exists(input)?;
        let technique = technique_for(&s.mode, s)?;
        // gifsicle gets ANSI argv on Windows: plain paths only.
        crate::tool_paths::with_tool_paths(input, output, |input, output| encode(input, output, s, technique))
    }
}

fn encode(input: &Path, output: &Path, s: &Settings, technique: &str) -> Result<()> {
    let staged = Staged::new(output, "gif");
    // Comments and extensions (loop count, delays) are kept by default.
    let mut a: Vec<OsString> = vec!["-O3".into(), "--no-warnings".into()];
    if technique == "gif.gifsicle_lossy" {
        // Quality 100 -> lossy 0 ... quality 1 -> lossy ~200.
        let lossy = (100 - quality(&s.mode).unwrap_or(82) as u32) * 2;
        a.push(format!("--lossy={lossy}").into());
    }
    a.extend([input.into(), "-o".into(), staged.path().into()]);
    run_checked(&crate::tool::GIFSICLE, &a)?;
    staged.commit()
}
