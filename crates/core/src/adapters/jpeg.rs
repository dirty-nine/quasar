//! JPEG: lossless via `jpegtran`, lossy via `cjpeg` (mozjpeg) re-encode.

use super::{abs, os, pick, quality, require_exists, run_checked, Staged};
use crate::compressor::{Compressor, TechniqueInfo};
use crate::types::SkipReason;
use crate::{Error, Mode, Result, Settings};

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
        readable(&std::fs::read(input)?)?;
    } else {
        let data = std::fs::read(input)?;
        let kept = readable(&data)?;
        let q = quality(&s.mode).unwrap_or(82);
        if matches!(s.mode, Mode::Lossy { .. }) {
            // Smallest: the slower, stronger encoder.
            let ppm = Staged::new(output, "ppm");
            run_checked(&crate::tool::DJPEG, &[OsString::from("-outfile"), ppm.path().into(), input.into()])?;
            let a = os(&["-quality", &q.to_string(), "-optimize", "-progressive", "-outfile"])
                .into_iter()
                .chain([staged.path().into(), ppm.path().into()])
                .collect::<Vec<_>>();
            run_checked(&crate::tool::CJPEG, &a)?;
            let mut out = std::fs::read(staged.path())?;
            splice(&mut out, kept);
            std::fs::write(staged.path(), out)?;
        } else {
            resave(&data, kept, staged.path(), q)?;
        }
    }
    staged.commit()
}

/// Re-saves a JPEG inside this process: no external tools, no temp files.
/// The photo's own metadata segments are carried over byte for byte.
fn resave(data: &[u8], kept: Vec<u8>, output: &Path, quality: u8) -> Result<()> {
    use zune_jpeg::zune_core::{colorspace::ColorSpace, options::DecoderOptions};
    let corrupt = |m: &str| Error::skip(SkipReason::Corrupt, m);
    let mut head = zune_jpeg::JpegDecoder::new(data);
    head.decode_headers().map_err(|_| corrupt("unreadable JPEG header"))?;
    let (from, to) = match head.info().map(|i| i.components) {
        Some(1) => (ColorSpace::Luma, jpeg_encoder::ColorType::Luma),
        Some(3) => (ColorSpace::YCbCr, jpeg_encoder::ColorType::Ycbcr),
        _ => return Err(Error::skip(SkipReason::Unsupported, "CMYK JPEG")),
    };
    let options = DecoderOptions::default().set_strict_mode(true).jpeg_set_out_colorspace(from);
    let mut decoder = zune_jpeg::JpegDecoder::new_with_options(data, options);
    let pixels = decoder.decode().map_err(|_| corrupt("damaged JPEG data"))?;
    let (w, h) = decoder.dimensions().ok_or_else(|| corrupt("JPEG without a size"))?;

    let mut out = Vec::with_capacity(data.len() / 2);
    let mut encoder = jpeg_encoder::Encoder::new(&mut out, quality);
    encoder.set_sampling_factor(jpeg_encoder::SamplingFactor::F_2_2);
    encoder
        .encode(&pixels, w as u16, h as u16, to)
        .map_err(|e| Error::Tool(format!("could not encode the JPEG: {e}")))?;
    splice(&mut out, kept);
    std::fs::write(output, out)?;
    Ok(())
}

/// The metadata of a photo that is safe to re-save: whole, and with no video
/// clip appended (phones do that for "motion photos"; re-saving drops it).
fn readable(data: &[u8]) -> Result<Vec<u8>> {
    let (kept, end) = split(data).ok_or_else(|| Error::skip(SkipReason::Corrupt, "not a complete JPEG"))?;
    if data[end..].windows(4).any(|w| w == b"ftyp") {
        return Err(Error::skip(SkipReason::Unsupported, "photo has a video clip inside"));
    }
    Ok(kept)
}

/// A whole JPEG from start marker to end marker (not cut off).
pub(crate) fn is_complete(p: &Path) -> std::io::Result<bool> {
    Ok(split(&std::fs::read(p)?).is_some())
}

/// Puts the original's metadata after the start marker and the encoder's own
/// JFIF segment, if it wrote one.
fn splice(out: &mut Vec<u8>, kept: Vec<u8>) {
    let at = if out.get(2..4) == Some(&[0xFF, 0xE0]) {
        4 + u16::from_be_bytes([out[4], out[5]]) as usize
    } else {
        2
    };
    out.splice(at..at, kept);
}

/// The metadata segments (EXIF, XMP, ICC, comments) and where the image ends.
/// `None` when the file is cut off or not a JPEG.
fn split(d: &[u8]) -> Option<(Vec<u8>, usize)> {
    if !d.starts_with(&[0xFF, 0xD8]) {
        return None;
    }
    let (mut kept, mut i) = (Vec::new(), 2);
    loop {
        // Skip compressed pixel data, stuffed bytes, restarts and padding.
        while i + 1 < d.len() && !(d[i] == 0xFF && !matches!(d[i + 1], 0x00 | 0x01 | 0xD0..=0xD7 | 0xFF)) {
            i += 1;
        }
        let marker = *d.get(i + 1)?;
        if marker == 0xD9 {
            return Some((kept, i + 2));
        }
        let len = u16::from_be_bytes([*d.get(i + 2)?, *d.get(i + 3)?]) as usize;
        let segment = d.get(i..i + 2 + len)?;
        // APP0 (JFIF) and APP14 (Adobe colour) describe the old encoding.
        if matches!(marker, 0xE1..=0xED | 0xEF | 0xFE) {
            kept.extend_from_slice(segment);
        }
        i += 2 + len;
    }
}
