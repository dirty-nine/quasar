//! Perceptual quality check (SSIM through ffmpeg's `ssim` filter).

use crate::adapters::{abs, run_checked};
use crate::{Error, Result, Settings};
use std::ffi::OsString;
use std::path::Path;

/// Every Nth frame is compared for video, keeping long clips fast.
const VIDEO_SAMPLE_EVERY: u32 = 5;

const VIDEO_EXTS: [&str; 7] = ["mp4", "mov", "mkv", "avi", "webm", "m4v", "wmv"];

fn is_video(p: &Path) -> bool {
    p.extension()
        .map(|e| VIDEO_EXTS.contains(&e.to_string_lossy().to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

/// SSIM between `original` and `candidate` in 0.0..=1.0 (1.0 = identical).
/// Images compare the first frame; video compares the mean over sampled
/// frames. Differing dimensions or any ffmpeg failure is an `Err`.
pub fn ssim(original: &Path, candidate: &Path) -> Result<f32> {
    let video = is_video(original);
    // Same pixel format on both sides; sampling for video.
    let pre = if video {
        format!("select='not(mod(n\\,{VIDEO_SAMPLE_EVERY}))',setpts=N/TB,format=yuv444p")
    } else {
        "trim=end_frame=1,format=yuv444p".to_string()
    };
    let graph = format!("[0:v:0]{pre}[a];[1:v:0]{pre}[b];[a][b]ssim");
    let mut args: Vec<OsString> = ["-nostdin", "-hide_banner", "-v", "info"].map(OsString::from).to_vec();
    for p in [original, candidate] {
        args.push("-i".into());
        args.push(abs(p).into());
    }
    args.extend(["-lavfi".into(), graph.into(), "-an".into(), "-f".into(), "null".into(), "-".into()]);
    let out = run_checked(&crate::tool::FFMPEG, &args)?;
    parse_all(&String::from_utf8_lossy(&out.stderr))
}

/// Finds the `SSIM ... All:<x>` summary line and returns `x`.
fn parse_all(log: &str) -> Result<f32> {
    for line in log.lines().rev() {
        if let Some(i) = line.find("SSIM ") {
            if let Some(j) = line[i..].find("All:") {
                let rest = &line[i + j + 4..];
                let num: String = rest
                    .chars()
                    .take_while(|c| c.is_ascii_digit() || matches!(c, '.' | '-' | 'e' | 'E' | '+'))
                    .collect();
                if let Ok(v) = num.parse::<f32>() {
                    if v.is_finite() {
                        return Ok(v.clamp(0.0, 1.0));
                    }
                }
            }
        }
    }
    Err(Error::Tool("ffmpeg ssim produced no readable score".to_string()))
}

/// Lowest SSIM threshold a user may set explicitly. A hand-edited preset
/// with a lower value (even 0) is raised to this, so the check can never be
/// switched off by a settings file.
pub const MIN_EXPLICIT_THRESHOLD: f32 = 0.80;

/// Automatic threshold for Visually lossless.
pub const VISUALLY_LOSSLESS_THRESHOLD: f32 = 0.98;

/// Automatic threshold for the Lossy slider: linear in the chosen quality,
/// from 0.93 at q30 (the slider's lowest) to 0.985 at q95 (its highest),
/// clamped to that range outside it, and always within [0.85, 1.0].
/// Monotone: a lower quality never gets a stricter check. Measured on a
/// q93 photo re-encoded with libjpeg (final review): q30 0.9715,
/// q45 0.9788, q60 0.9832, q75 0.9878 — each passes its own threshold
/// (0.930 / 0.943 / 0.955 / 0.968), while a visibly damaged copy (blur,
/// blocking, a flat image: SSIM well below 0.9) still fails.
pub fn lossy_threshold(quality: u8) -> f32 {
    let q = f32::from(quality.clamp(30, 95));
    (0.93 + (q - 30.0) / 65.0 * 0.055).clamp(0.85, 1.0)
}

/// The threshold the quality gate (pipeline and estimator) applies:
/// `quality_threshold` when the user set one (clamped to
/// [`MIN_EXPLICIT_THRESHOLD`]..=1.0), otherwise derived from the mode.
/// Lossless is gated separately (identical pixels); 1.0 is returned for it.
pub fn effective_threshold(s: &Settings) -> f32 {
    match s.quality_threshold {
        Some(t) if t.is_finite() => t.clamp(MIN_EXPLICIT_THRESHOLD, 1.0),
        Some(_) => VISUALLY_LOSSLESS_THRESHOLD,
        None => match s.mode {
            crate::Mode::Lossless => 1.0,
            crate::Mode::VisuallyLossless => VISUALLY_LOSSLESS_THRESHOLD,
            crate::Mode::Lossy { quality } => lossy_threshold(quality),
        },
    }
}

/// True when `score` meets the effective quality threshold.
pub fn passes(score: f32, s: &Settings) -> bool {
    score >= effective_threshold(s)
}

/// [`ssim`] for two JPEGs, computed in this process (no ffmpeg start per
/// photo). Same window and weighting as ffmpeg's `ssim` filter on 4:2:0.
pub fn jpeg_ssim(original: &Path, candidate: &Path) -> Result<f32> {
    let (x, y) = (std::fs::read(original)?, std::fs::read(candidate)?);
    // Compare in the original's chroma layout, as ffmpeg does: the thresholds
    // were set against ffmpeg's scores.
    let step = chroma_step(&x);
    let (a, b) = (planes(original, &x, step)?, planes(candidate, &y, step)?);
    if a.len() != b.len() || a.iter().zip(&b).any(|(x, y)| (x.1, x.2) != (y.1, y.2)) {
        return Err(Error::Tool("the copy has a different size or colour layout".to_string()));
    }
    let weight = |i: usize| (a[i].1 * a[i].2) as f64;
    let total: f64 = (0..a.len()).map(weight).sum();
    Ok((0..a.len()).map(|i| plane_ssim(&a[i].0, &b[i].0, a[i].1, a[i].2) * weight(i) / total).sum::<f64>() as f32)
}

type Plane = (Vec<u8>, usize, usize);

/// How many luma pixels one chroma sample covers (from the frame header).
fn chroma_step(d: &[u8]) -> (usize, usize) {
    let mut i = 2;
    while i + 12 < d.len() && d[i] == 0xFF {
        if matches!(d[i + 1], 0xC0..=0xC2) {
            let luma = d[i + 11];
            return (((luma >> 4) as usize).clamp(1, 4), ((luma & 15) as usize).clamp(1, 4));
        }
        i += 2 + u16::from_be_bytes([d[i + 2], d[i + 3]]) as usize;
    }
    (2, 2)
}

/// Full-size luma, plus both chroma planes averaged down by `step`.
fn planes(p: &Path, data: &[u8], (sx, sy): (usize, usize)) -> Result<Vec<Plane>> {
    use zune_jpeg::zune_core::{colorspace::ColorSpace, options::DecoderOptions};
    let bad = |m: &str| Error::Tool(format!("cannot decode {}: {m}", p.display()));
    let mut head = zune_jpeg::JpegDecoder::new(data);
    head.decode_headers().map_err(|_| bad("header"))?;
    let colour = head.info().map(|i| i.components) != Some(1);
    let space = if colour { ColorSpace::YCbCr } else { ColorSpace::Luma };
    let options = DecoderOptions::default().jpeg_set_out_colorspace(space);
    let mut d = zune_jpeg::JpegDecoder::new_with_options(data, options);
    let px = d.decode().map_err(|_| bad("data"))?;
    let (w, h) = d.dimensions().ok_or_else(|| bad("size"))?;
    if !colour {
        return Ok(vec![(px, w, h)]);
    }
    let mut out = vec![(px.iter().step_by(3).copied().collect(), w, h)];
    let (cw, ch) = (w / sx, h / sy);
    for c in 1..3 {
        let at = |x: usize, y: usize| px[(y * w + x) * 3 + c] as u32;
        let mut plane = Vec::with_capacity(cw * ch);
        for y in 0..ch {
            for x in 0..cw {
                let sum: u32 = (0..sy).flat_map(|j| (0..sx).map(move |i| (i, j))).map(|(i, j)| at(sx * x + i, sy * y + j)).sum();
                let n = (sx * sy) as u32;
                plane.push(((sum + n / 2) / n) as u8);
            }
        }
        out.push((plane, cw, ch));
    }
    Ok(out)
}

/// Mean SSIM of 8x8 windows placed every 4 pixels.
fn plane_ssim(a: &[u8], b: &[u8], w: usize, h: usize) -> f64 {
    let (bw, bh) = (w / 4, h / 4);
    if bw < 2 || bh < 2 {
        return if a == b { 1.0 } else { 0.0 };
    }
    // Per 4x4 block: sum a, sum b, sum of squares, sum of products.
    let row = |y: usize| -> Vec<[i64; 4]> {
        (0..bw)
            .map(|x| {
                let mut s = [0i64; 4];
                for j in 0..4 {
                    let start = (y * 4 + j) * w + x * 4;
                    for i in start..start + 4 {
                        let (p, q) = (a[i] as i64, b[i] as i64);
                        s[0] += p;
                        s[1] += q;
                        s[2] += p * p + q * q;
                        s[3] += p * q;
                    }
                }
                s
            })
            .collect()
    };
    let (c1, c2) = (416.0f64, 235963.0f64);
    let mut above = row(0);
    let mut sum = 0.0;
    for y in 1..bh {
        let below = row(y);
        for x in 0..bw - 1 {
            let s: [i64; 4] = std::array::from_fn(|k| above[x][k] + above[x + 1][k] + below[x][k] + below[x + 1][k]);
            let (s1, s2) = (s[0] as f64, s[1] as f64);
            let vars = s[2] as f64 * 64.0 - s1 * s1 - s2 * s2;
            let covar = s[3] as f64 * 64.0 - s1 * s2;
            sum += (2.0 * s1 * s2 + c1) * (2.0 * covar + c2) / ((s1 * s1 + s2 * s2 + c1) * (vars + c2));
        }
        above = below;
    }
    sum / ((bw - 1) * (bh - 1)) as f64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Mode;

    fn lossy(q: u8) -> Settings {
        Settings { mode: Mode::Lossy { quality: q }, ..Settings::default() }
    }

    #[test]
    fn automatic_threshold_follows_the_mode_and_the_slider() {
        assert_eq!(effective_threshold(&Settings::default()), 0.98);
        assert_eq!(effective_threshold(&Settings { mode: Mode::Lossless, ..Settings::default() }), 1.0);
        assert!((effective_threshold(&lossy(30)) - 0.93).abs() < 1e-6);
        assert!((effective_threshold(&lossy(95)) - 0.985).abs() < 1e-6);
        assert!((effective_threshold(&lossy(60)) - 0.955_384_6).abs() < 1e-5);
        // Below / above the slider's range: clamped, never outside [0.85, 1].
        assert_eq!(effective_threshold(&lossy(1)), effective_threshold(&lossy(30)));
        assert_eq!(effective_threshold(&lossy(100)), effective_threshold(&lossy(95)));
        // Monotone.
        let mut last = 0.0;
        for q in 0..=100u8 {
            let t = effective_threshold(&lossy(q));
            assert!(t >= last && (0.85..=1.0).contains(&t), "q{q}: {t}");
            last = t;
        }
        // The measured re-encodes pass at their own quality.
        for (q, ssim) in [(30, 0.9715), (45, 0.9788), (60, 0.9832), (75, 0.9878)] {
            assert!(passes(ssim, &lossy(q)), "q{q} ssim {ssim}");
        }
        assert!(!passes(0.90, &lossy(30)), "visible damage still fails");
    }

    #[test]
    fn explicit_threshold_wins_but_cannot_disable_the_check() {
        let s = |t: f32| Settings { quality_threshold: Some(t), ..lossy(30) };
        assert_eq!(effective_threshold(&s(0.99)), 0.99);
        assert_eq!(effective_threshold(&s(0.0)), MIN_EXPLICIT_THRESHOLD);
        assert_eq!(effective_threshold(&s(-5.0)), MIN_EXPLICIT_THRESHOLD);
        assert_eq!(effective_threshold(&s(2.0)), 1.0);
        assert_eq!(effective_threshold(&s(f32::NAN)), VISUALLY_LOSSLESS_THRESHOLD);
        assert!(!passes(0.5, &s(0.0)), "a preset with 0 does not switch the check off");
    }

    #[test]
    fn settings_files_keep_working() {
        // Old files carry a number (explicit), new defaults carry null (auto).
        let old: Settings = serde_json::from_str(r#"{"quality_threshold":0.95}"#).unwrap();
        assert_eq!(old.quality_threshold, Some(0.95));
        let missing: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(missing.quality_threshold, None);
        let null: Settings = serde_json::from_str(r#"{"quality_threshold":null}"#).unwrap();
        assert_eq!(null.quality_threshold, None);
    }
}
