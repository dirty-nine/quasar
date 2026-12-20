//! PNG: lossless via `oxipng`; lossy via `pngquant` followed by `oxipng`.

use crate::metadata::copy_metadata_with;
use super::{abs, failure, pick, quality, require_exists, run_checked, Staged};
use crate::compressor::{Compressor, TechniqueInfo};
use crate::{Error, Mode, Result, Settings, SkipReason};

/// Which technique will run for these settings, or why none can.
pub fn technique_for(mode: &Mode, s: &Settings) -> Result<&'static str> {
    match quality(mode) {
        None => pick(s, "png.oxipng", None),
        // pngquant is an optional extra: without it lossy PNG is still shrunk, losslessly, by oxipng.
        Some(_) => {
            let t = pick(s, "png.pngquant", Some("png.oxipng"))?;
            if t == "png.pngquant" && crate::tool::PNGQUANT.locate().is_err() {
                if let Ok(lossless) = pick(s, "png.oxipng", None) {
                    return Ok(lossless);
                }
            }
            Ok(t)
        }
    }
}

/// True if the PNG has an `acTL` chunk (APNG animation).
fn is_apng(path: &Path) -> Result<bool> {
    let data = std::fs::read(path)?;
    let mut pos = 8;
    while pos + 8 <= data.len() {
        let len = u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        let kind = &data[pos + 4..pos + 8];
        if kind == b"acTL" {
            return Ok(true);
        }
        if kind == b"IDAT" || kind == b"IEND" {
            return Ok(false);
        }
        pos = pos.saturating_add(12).saturating_add(len);
    }
    Ok(false)
}
use std::ffi::OsString;
use std::path::Path;

pub struct PngAdapter;

fn oxipng(input: &Path, out: &Path, mode: &Mode) -> Result<()> {
    // Only Smallest is worth the extra seconds of a higher effort level.
    let level = if matches!(mode, Mode::Lossy { .. }) { "4" } else { "1" };
    // No --strip: all ancillary chunks (eXIf, iCCP, ...) are kept.
    let a: Vec<OsString> = vec!["-o".into(), level.into(), "--out".into(), out.into(), input.into()];
    run_checked(&crate::tool::OXIPNG, &a).map(|_| ())
}

impl Compressor for PngAdapter {
    fn id(&self) -> &'static str {
        "png"
    }

    fn supports(&self, ext: &str, _mode: &Mode) -> bool {
        ext == "png"
    }

    fn techniques(&self) -> Vec<TechniqueInfo> {
        vec![
            TechniqueInfo {
                id: "png.oxipng",
                label: "PNG lossless optimise",
                kinds: vec!["image"],
                why: "Finds a smaller zlib/filter combination; pixels stay bit-identical.",
                why_not: "Savings are small on images that are already optimised. Animated PNG (APNG) is refused.",
                risk: "None: pixels are bit-identical.",
                typical_savings: "5-25%",
                lossy: false,
            },
            TechniqueInfo {
                id: "png.pngquant",
                label: "PNG palette quantise (pngquant)",
                kinds: vec!["image"],
                why: "Reduces to a 256-colour palette, then optimises; large savings on graphics and screenshots.",
                why_not: "Photos and smooth gradients can show banding; not reversible without the backup. pngquant drops ancillary chunks; EXIF and ICC are restored with exiftool when it is present, other chunks are lost. Animated PNG is refused.",
                risk: "Medium: colours are approximated.",
                typical_savings: "40-70%",
                lossy: true,
            },
        ]
    }

    fn compress(&self, input: &Path, output: &Path, s: &Settings) -> Result<()> {
        let (input, output) = (&abs(input), &abs(output));
        require_exists(input)?;
        let technique = technique_for(&s.mode, s)?;
        // oxipng/pngquant would drop the animation frames: refuse.
        if is_apng(input)? {
            return Err(Error::skip(SkipReason::Unsupported, "animated PNG (APNG) is not supported"));
        }
        // pngquant gets ANSI argv on Windows: plain paths only.
        crate::tool_paths::with_tool_paths(input, output, |input, output| encode(input, output, s, technique))
    }
}

fn encode(input: &Path, output: &Path, s: &Settings, technique: &str) -> Result<()> {
    let staged = Staged::new(output, "png");
    if technique == "png.oxipng" {
        oxipng(input, staged.path(), &s.mode)?;
    } else {
        let q = quality(&s.mode).unwrap_or(82);
        let quant = Staged::new(output, "quant");
        let range = format!("--quality={}-{}", q.saturating_sub(25).max(1), q);
        let a: Vec<OsString> = vec![
            range.into(),
            "--force".into(),
            "--output".into(),
            quant.path().into(),
            input.into(),
        ];
        let pngquant = crate::tool::PNGQUANT;
        let out = pngquant.run(&a)?;
        // Exit 99: the quality floor cannot be reached. An expected skip,
        // not a failure.
        if out.status.code() == Some(99) {
            return Err(Error::skip(
                SkipReason::QualityBelowThreshold,
                "pngquant cannot reach the requested quality for this image",
            ));
        }
        if !out.status.success() {
            return Err(failure(&pngquant, &out));
        }
        if s.technique_enabled("png.oxipng") {
            oxipng(quant.path(), staged.path(), &s.mode)?;
        } else {
            std::fs::copy(quant.path(), staged.path())?;
        }
        // pngquant drops eXIf/iCCP; restore them when exiftool exists.
        if crate::tool::EXIFTOOL.locate().is_ok() {
            copy_metadata_with(input, staged.path(), false, &[])?;
        }
    }
    staged.commit()
}
