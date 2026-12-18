//! JPEG: lossless via `jpegtran`, lossy via `cjpeg` (mozjpeg) re-encode.

use crate::metadata::copy_metadata_with;
use super::{abs, os, pick, quality, require_exists, run_checked, Staged};
use crate::compressor::{Compressor, TechniqueInfo};
use crate::{Mode, Result, Settings};

/// Which technique will run for these settings, or why none can.
pub fn technique_for(mode: &Mode, s: &Settings) -> Result<&'static str> {
    match quality(mode) {
        None => pick(s, "jpeg.jpegtran", None),
        Some(_) => pick(s, "jpeg.mozjpeg", Some("jpeg.jpegtran")),
    }
}
use std::ffi::OsString;
use std::path::Path;

pub struct JpegAdapter;

impl Compressor for JpegAdapter {
    fn id(&self) -> &'static str {
        "jpeg"
    }

    fn supports(&self, ext: &str, _mode: &Mode) -> bool {
        matches!(ext, "jpg" | "jpeg")
    }

    fn techniques(&self) -> Vec<TechniqueInfo> {
        vec![
            TechniqueInfo {
                id: "jpeg.jpegtran",
                label: "JPEG lossless optimise",
                kinds: vec!["image"],
                why: "Rebuilds Huffman tables and makes the file progressive without touching a single pixel.",
                why_not: "Savings are modest; already-optimised files barely shrink.",
                risk: "None: pixels are bit-identical.",
                typical_savings: "5-15%",
                lossy: false,
            },
            TechniqueInfo {
                id: "jpeg.mozjpeg",
                label: "JPEG re-encode (mozjpeg)",
                kinds: vec!["image"],
                why: "Re-encodes with an optimising encoder at a chosen quality for much bigger savings.",
                why_not: "Quality drops slightly and the loss is not reversible without the backup. EXIF/ICC/XMP are copied back with exiftool, which must be present.",
                risk: "Low at the default quality (82); visible artefacts at low quality.",
                typical_savings: "20-50%",
                lossy: true,
            },
        ]
    }

    fn compress(&self, input: &Path, output: &Path, s: &Settings) -> Result<()> {
        let (input, output) = (&abs(input), &abs(output));
        require_exists(input)?;
        let technique = technique_for(&s.mode, s)?;
        // jpegtran/djpeg/cjpeg get ANSI argv on Windows: plain paths only.
        crate::tool_paths::with_tool_paths(input, output, |input, output| encode(input, output, s, technique))
    }
}

fn encode(input: &Path, output: &Path, s: &Settings, technique: &str) -> Result<()> {
    let staged = Staged::new(output, "jpeg");
    if technique == "jpeg.jpegtran" {
        // `-copy all` keeps EXIF, ICC, XMP and comments.
        let a = vec![
            OsString::from("-optimize"),
            "-progressive".into(),
            "-copy".into(),
            "all".into(),
            "-outfile".into(),
            staged.path().into(),
            input.into(),
        ];
        run_checked(&crate::tool::JPEGTRAN, &a)?;
    } else {
        let q = quality(&s.mode).unwrap_or(82).to_string();
        // Decode to PPM, then re-encode: cjpeg builds without JPEG
        // input support cannot read a JPEG directly.
        let ppm = Staged::new(output, "ppm");
        run_checked(
            &crate::tool::DJPEG,
            &[OsString::from("-outfile"), ppm.path().into(), input.into()],
        )?;
        let a = os(&["-quality", &q, "-optimize", "-progressive", "-outfile"])
            .into_iter()
            .chain([staged.path().into(), ppm.path().into()])
            .collect::<Vec<_>>();
        run_checked(&crate::tool::CJPEG, &a)?;
        // Re-encoding drops EXIF/ICC/XMP; put them all back or fail.
        // djpeg does not rotate, so the orientation tag stays valid.
        copy_metadata_with(input, staged.path(), false, &[])?;
    }
    staged.commit()
}
