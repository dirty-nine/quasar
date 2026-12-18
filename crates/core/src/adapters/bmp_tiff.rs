//! BMP and TIFF: TIFF is repacked with libtiff's `tiffcp -c zip`; BMP with
//! `ffmpeg`, only if the pixel format and size are unchanged.

use crate::metadata::copy_metadata_with;
use super::{abs, pick, require_exists, run_checked, Staged};
use crate::compressor::{Compressor, TechniqueInfo};
use crate::{Error, Mode, Result, Settings};
use std::ffi::OsString;
use std::path::Path;

pub struct BmpTiffAdapter;

impl Compressor for BmpTiffAdapter {
    fn id(&self) -> &'static str {
        "bmp_tiff"
    }

    /// Always lossless, so every mode is accepted.
    fn supports(&self, ext: &str, _mode: &Mode) -> bool {
        matches!(ext, "bmp" | "tiff" | "tif")
    }

    fn techniques(&self) -> Vec<TechniqueInfo> {
        vec![
            TechniqueInfo {
                id: "bmp_tiff.tiff_deflate",
                label: "TIFF Deflate compression",
                kinds: vec!["image"],
                why: "Stores the pixels with lossless Deflate compression instead of raw (libtiff tiffcp).",
                why_not: "Little to gain if the TIFF is already compressed.",
                risk: "None: all pages, tags (Exif/GPS copied back with exiftool, which must be present), ICC profile and bit depth are kept.",
                typical_savings: "30-80%",
                lossy: false,
            },
            TechniqueInfo {
                id: "bmp_tiff.bmp_repack",
                label: "BMP repack",
                kinds: vec!["image"],
                why: "Rewrites the BMP without padding or unused header data.",
                why_not: "BMP is uncompressed; savings are usually negligible and the file is then skipped.",
                risk: "None: pixels are identical.",
                typical_savings: "0-2%",
                lossy: false,
            },
        ]
    }

    fn compress(&self, input: &Path, output: &Path, s: &Settings) -> Result<()> {
        let (input, output) = (&abs(input), &abs(output));
        require_exists(input)?;
        let ext = ext_lower(input);
        let technique = technique_for(&ext, s)?;
        if technique == "bmp_tiff.tiff_deflate" {
            // tiffcp gets ANSI argv on Windows: plain paths only.
            return crate::tool_paths::with_tool_paths(input, output, tiff_deflate);
        }
        let staged = Staged::new(output, "img");
        // BMP: repack with ffmpeg (UTF-8 paths on every platform).
        let a: Vec<OsString> = vec![
            "-nostdin".into(),
            "-y".into(),
            "-v".into(),
            "error".into(),
            "-i".into(),
            input.into(),
            "-c:v".into(),
            "bmp".into(),
            "-frames:v".into(),
            "1".into(),
            "-update".into(),
            "1".into(),
            staged.path().into(),
        ];
        run_checked(&crate::tool::FFMPEG, &a)?;
        // The repack must keep the pixel format and size exactly.
        let (before, after) = (probe(input)?, probe(staged.path())?);
        if before != after {
            return Err(Error::Tool(format!(
                "BMP repack changed the pixel format or size ({before} -> {after})"
            )));
        }
        // Never hand back a repack that is larger; give the original
        // bytes so the pipeline's min-gain rule skips it.
        if std::fs::metadata(staged.path())?.len() >= std::fs::metadata(input)?.len() {
            std::fs::copy(input, staged.path())?;
        }
        staged.commit()
    }
}

fn tiff_deflate(input: &Path, output: &Path) -> Result<()> {
    let staged = Staged::new(output, "img");
    // libtiff keeps every page, tag, ICC profile and the bit depth.
    let a: Vec<OsString> = vec!["-c".into(), "zip".into(), input.into(), staged.path().into()];
    run_checked(&crate::tool::TIFFCP, &a)?;
    // tiffcp drops the Exif/GPS sub-IFDs; put every tag back or fail.
    copy_metadata_with(input, staged.path(), false, &[])?;
    staged.commit()
}

fn ext_lower(p: &Path) -> String {
    p.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default()
}

/// Which technique will run for a file with this extension, or why none can.
pub fn technique_for(ext: &str, s: &Settings) -> Result<&'static str> {
    pick(s, if ext == "bmp" { "bmp_tiff.bmp_repack" } else { "bmp_tiff.tiff_deflate" }, None)
}

/// "pix_fmt,width,height" of the first video stream.
fn probe(p: &Path) -> Result<String> {
    let a: Vec<OsString> = vec![
        "-v".into(),
        "error".into(),
        "-select_streams".into(),
        "v:0".into(),
        "-show_entries".into(),
        "stream=pix_fmt,width,height".into(),
        "-of".into(),
        "csv=p=0".into(),
        p.into(),
    ];
    let out = run_checked(&crate::tool::FFPROBE, &a)?;
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}
