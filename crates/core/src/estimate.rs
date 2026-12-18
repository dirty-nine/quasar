//! Sample-based estimate of how many bytes a run would save.
//!
//! Nothing here touches the originals: sampled files are only read, and the
//! real adapters write into a private scratch directory (the system temp
//! directory, or a caller-supplied one; never next to the originals) that a
//! drop guard removes on every path, including errors, panics and cancel.
//!
//! Method
//! - Eligible files mirror the pipeline's gates: kind Image/Video (per
//!   `s.images`/`s.videos`), RAW only with `include_raw`, sidecars and other
//!   files ignored, zero-byte files and our own temp files ignored, and only
//!   extensions a registered, enabled compressor handles for the mode.
//! - Stratified by extension. Images: up to `sample` files per extension,
//!   chosen with a seeded splitmix64 shuffle (deterministic for a seed,
//!   independent of the input order). Video: up to [`VIDEO_SAMPLES`] files
//!   per extension, each reduced to a [`CLIP_SECS`]-second clip (`ffmpeg -t 5
//!   -c copy`, same container) first; if the cut fails the whole file is used
//!   when under [`WHOLE_FILE_FALLBACK_BYTES`], else it is skipped with a note.
//! - Each sample is compressed with the real adapter and then goes through
//!   the pipeline's decisions: the size gate (a gain below `s.min_gain_pct`
//!   counts as 0 saved) and the quality gate (`quality::ssim` of the sample
//!   or clip against the candidate, `quality::passes` for lossy modes, SSIM
//!   == 1.0 for Lossless). A sample failing the quality gate counts as 0
//!   saved, unless (images in a lossy mode, as in the pipeline) the
//!   format's lossless technique, tried next, passes; the share still
//!   failing per extension is reported in
//!   [`Estimate::quality_skipped`] (and in `notes` above 25%). A gate that
//!   ERRORS (decode/ffmpeg failure) also counts 0 but is reported only as a
//!   note, not in that percentage. A lossless retry that errors (tool
//!   missing or failing) also leaves the sample at 0 saved, as the pipeline
//!   reports it as the quality skip. Neither retries HEIC or a lossy WebP
//!   (`pipeline::lossless_retry_can_gain`).
//! - Gate ORDER differs from the pipeline, deliberately: the pipeline runs
//!   the quality gate (SSIM) before the size gate, the estimator runs SSIM
//!   only for a sample that already cleared the size gate (SSIM is the
//!   expensive part). So a lossy sample that fails BOTH gates is counted as
//!   "no gain" here and gets no lossless retry, while the pipeline sees the
//!   quality failure first and does retry losslessly, which may save bytes.
//!   The estimate is therefore conservative for such files: it can only
//!   UNDER-estimate them, never promise savings the run does not deliver.
//!   Not mirrored:
//!   the decode verification and the full decode of lossless video, which
//!   cost much more than they change.
//! - Extrapolation is by BYTES, not duration: byte-weighted savings
//!   ratio of the extension's samples (sum saved / sum sampled bytes; clip
//!   bytes for video) times the total size of that extension's
//!   eligible files. `low`/`high` are ratio -/+ one standard error (ratio-estimator, from the
//!   size-weighted residuals) clamped to
//!   [0, 1]; a single sample uses +/-25% relative. When every file of an
//!   image extension was sampled the result is exact (low == high).
//! - Sampled bytes are capped at [`MAX_SAMPLED_BYTES`]; the largest
//!   candidates beyond the cap are skipped and noted (each extension keeps at
//!   least its smallest candidate).
//!
//! Cancellation: run inside [`crate::cancel::with_token`]; the estimate
//! returns `Err(Error::Cancelled)` as soon as the ambient token is cancelled
//! (a running sidecar is killed), with the scratch directory removed.

use crate::adapters::abs;
use crate::compressor::Registry;
use crate::pipeline::{heif_png, passes_size_gate, TEMP_MARKER};
use crate::{quality, Mode};
use crate::{cancel, Error, FileEntry, FileKind, Result, Settings};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Upper bound on the bytes compressed while sampling.
pub const MAX_SAMPLED_BYTES: u64 = 200 * 1024 * 1024;
/// Videos sampled per extension.
pub const VIDEO_SAMPLES: usize = 3;
/// Length of the clip cut from each sampled video.
pub const CLIP_SECS: u32 = 5;
/// A video whose clip cannot be cut is sampled whole only below this size.
pub const WHOLE_FILE_FALLBACK_BYTES: u64 = 50 * 1024 * 1024;
/// Relative spread used when an extension has a single sample.
const SINGLE_SAMPLE_SPREAD: f64 = 0.25;

/// Estimated bytes saved by a run.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Estimate {
    /// Conservative total bytes saved.
    pub low: u64,
    /// Optimistic total bytes saved.
    pub high: u64,
    /// `(ext, low, high)` bytes saved per extension, sorted by extension.
    pub by_ext: Vec<(String, u64, u64)>,
    /// Human-readable caveats (failed samples, missing tools, caps...).
    pub notes: Vec<String>,
    /// `(ext, percent)` of an extension's samples rejected by the quality
    /// gate (the pipeline would skip those files), sorted by extension.
    pub quality_skipped: Vec<(String, f32)>,
}

/// Samples failing the quality gate above this share are called out in notes.
const QUALITY_NOTE_PCT: f32 = 25.0;
/// Same as the pipeline's lossless requirement.
const LOSSLESS_SSIM: f32 = 1.0 - 1e-6;

/// [`estimate_with_progress`] without progress reporting.
pub fn estimate(files: &[FileEntry], reg: &Registry, s: &Settings, sample: usize, seed: u64) -> Result<Estimate> {
    estimate_with_progress(files, reg, s, sample, seed, |_, _| {})
}

/// `progress(done, total)` is called before the first sample and after each
/// sample (`total` = samples planned).
pub fn estimate_with_progress(
    files: &[FileEntry],
    reg: &Registry,
    s: &Settings,
    sample: usize,
    seed: u64,
    progress: impl Fn(u64, u64),
) -> Result<Estimate> {
    estimate_in(files, reg, s, sample, seed, None, None, &progress)
}

/// Full form: `temp_base` is where the scratch directory is created
/// (default: the system temp directory); `max_sample_bytes` overrides
/// [`MAX_SAMPLED_BYTES`].
#[allow(clippy::too_many_arguments)]
pub fn estimate_in(
    files: &[FileEntry],
    reg: &Registry,
    s: &Settings,
    sample: usize,
    seed: u64,
    temp_base: Option<&Path>,
    max_sample_bytes: Option<u64>,
    progress: &dyn Fn(u64, u64),
) -> Result<Estimate> {
    let mut notes: Vec<String> = Vec::new();

    // Eligible files per extension.
    let mut groups: BTreeMap<String, Vec<&FileEntry>> = BTreeMap::new();
    for f in files {
        if let Some(ext) = eligible_ext(f, reg, s) {
            groups.entry(ext).or_default().push(f);
        }
    }
    if groups.is_empty() {
        notes.push("No files to compress: nothing in this folder is eligible for the current settings.".to_string());
        return Ok(Estimate { low: 0, high: 0, by_ext: vec![], notes, quality_skipped: vec![] });
    }

    // Choose the samples.
    struct Plan<'a> {
        ext: String,
        video: bool,
        picks: Vec<&'a FileEntry>,
    }
    let mut plans: Vec<Plan> = Vec::new();
    for (ext, mut v) in groups.iter().map(|(k, v)| (k.clone(), v.clone())) {
        v.sort_by(|a, b| a.path.cmp(&b.path));
        let video = v[0].kind == FileKind::Video;
        let want = if video { VIDEO_SAMPLES } else { sample.max(1) };
        let mut rng = SplitMix64(seed ^ fnv(&ext));
        shuffle(&mut v, &mut rng);
        v.truncate(want);
        plans.push(Plan { ext, video, picks: v });
    }
    // Byte cap (images are charged by original size, videos by clip size
    // when sampled): smallest candidates first, each extension keeps one.
    let mut budget = max_sample_bytes.unwrap_or(MAX_SAMPLED_BYTES);
    let mut cands: Vec<(u64, usize, usize)> = Vec::new();
    for (pi, p) in plans.iter().enumerate() {
        if !p.video {
            for (i, f) in p.picks.iter().enumerate() {
                cands.push((f.size, pi, i));
            }
        }
    }
    cands.sort();
    let mut keep: Vec<Vec<bool>> = plans.iter().map(|p| vec![p.video; p.picks.len()]).collect();
    let mut kept_any = vec![false; plans.len()];
    for (size, pi, i) in cands {
        if size <= budget {
            budget -= size;
            keep[pi][i] = true;
            kept_any[pi] = true;
        } else if !kept_any[pi] {
            keep[pi][i] = true;
            kept_any[pi] = true;
            budget = budget.saturating_sub(size);
        }
    }
    let mut dropped = 0usize;
    for (pi, p) in plans.iter_mut().enumerate() {
        let before = p.picks.len();
        let mut k = keep[pi].iter();
        p.picks.retain(|_| *k.next().unwrap());
        dropped += before - p.picks.len();
    }
    if dropped > 0 {
        notes.push(format!(
            "{dropped} large file(s) were not sampled to keep the estimate quick (limit {} MB of samples); their extensions are extrapolated from the other samples.",
            max_sample_bytes.unwrap_or(MAX_SAMPLED_BYTES) / (1024 * 1024)
        ));
    }

    let scratch = Scratch::create(temp_base)?;
    let total_samples: u64 = plans.iter().map(|p| p.picks.len() as u64).sum();
    let mut done = 0u64;
    progress(0, total_samples);
    let mut video_budget = budget;
    let mut counter = 0u64;

    let mut by_ext: Vec<(String, u64, u64)> = Vec::new();
    let mut quality_skipped: Vec<(String, f32)> = Vec::new();
    for p in &plans {
        let eligible_bytes: u64 = groups[&p.ext].iter().map(|f| f.size).sum();
        let eligible_count = groups[&p.ext].len();
        // (sampled bytes, bytes saved after both gates) per sample.
        let mut samples: Vec<(f64, f64)> = Vec::new();
        let mut gate_errors: Vec<String> = Vec::new();
        let mut saved_exact: u64 = 0;
        let mut errors: Vec<String> = Vec::new();
        let mut skipped_video = 0usize;
        let mut quality_fail = 0usize;
        let compressor = reg.for_file(&p.ext, s).expect("eligible extensions have a compressor");
        // Lossless retry for images (mirrors `pipeline::process_file`).
        let fallback: Option<(&dyn crate::compressor::Compressor, Settings)> = if p.video || matches!(s.mode, Mode::Lossless) {
            None
        } else {
            let ls = Settings { mode: Mode::Lossless, ..s.clone() };
            reg.for_file(&p.ext, &ls).map(|c| (c, ls))
        };

        for f in &p.picks {
            check_cancel()?;
            counter += 1;
            let before_seen = std::cell::Cell::new(f.size);
            let result = (|| -> Result<Option<(u64, u64, Gate)>> {
                // The file actually compressed, and how many bytes it stands for.
                let (input, _clip_guard): (PathBuf, Option<TempPath>) = if p.video {
                    let clip = scratch.path(&format!("clip-{counter}.{}", p.ext));
                    let guard = TempPath(clip.clone());
                    match cut_clip(&f.path, &clip) {
                        Ok(()) => (clip, Some(guard)),
                        Err(Error::Cancelled) => return Err(Error::Cancelled),
                        Err(_) if f.size < WHOLE_FILE_FALLBACK_BYTES => (f.path.clone(), None),
                        Err(_) => return Ok(None),
                    }
                } else {
                    (f.path.clone(), None)
                };
                let before = std::fs::metadata(&input)?.len();
                before_seen.set(before);
                if before == 0 {
                    return Ok(None);
                }
                if p.video {
                    if before > video_budget {
                        return Ok(None);
                    }
                    video_budget -= before;
                }
                let out = scratch.path(&format!("sample-{counter}.{}", p.ext));
                let _out_guard = TempPath(out.clone());
                // One compress + gates with the given settings; an adapter's
                // own quality skip (pngquant) is a quality rejection.
                let attempt = |c: &dyn crate::compressor::Compressor, st: &Settings, tag: &str| -> Result<(u64, Gate)> {
                    match c.compress(&input, &out, st) {
                        Ok(()) => {}
                        Err(Error::Skip(crate::SkipReason::QualityBelowThreshold, _)) => return Ok((before, Gate::Reject)),
                        // Left alone by the run (HEIC with HDR/depth data): saves nothing.
                        Err(Error::Skip(crate::SkipReason::HasAuxiliaryImages, _)) => return Ok((before, Gate::NoGain)),
                        Err(e) => return Err(e),
                    }
                    check_cancel()?;
                    let after = std::fs::metadata(&out)?.len();
                    // Only a sample that clears the size gate needs the quality
                    // gate. (The pipeline checks quality first; see the module
                    // doc: a sample failing both is NoGain here, not retried,
                    // which makes the estimate conservative.)
                    let gate = if passes_size_gate(before, after, st) {
                        quality_gate(&input, &out, &scratch, &format!("{counter}{tag}"), st)?
                    } else {
                        Gate::NoGain
                    };
                    Ok((after, gate))
                };
                let (mut after, mut gate) = attempt(compressor, s, "")?;
                // The pipeline retries an image that failed the quality
                // gate with the lossless technique; so does the sample.
                // Same per-file exclusions as the pipeline (HEIC, lossy WebP).
                let fallback = fallback.as_ref().filter(|_| crate::pipeline::lossless_retry_can_gain(&f.path, &p.ext));
                if let (Gate::Reject, Some((c, ls))) = (&gate, fallback) {
                    let _ = std::fs::remove_file(&out);
                    match attempt(*c, ls, "-lossless") {
                        Ok((a, Gate::Pass)) => (after, gate) = (a, Gate::Pass),
                        Err(Error::Cancelled) => return Err(Error::Cancelled),
                        _ => {}
                    }
                }
                Ok(Some((before, after, gate)))
            })();
            done += 1;
            progress(done, total_samples);
            match result {
                Err(Error::Cancelled) => return Err(Error::Cancelled),
                Err(e) => {
                    check_cancel()?;
                    errors.push(e.to_string());
                    samples.push((before_seen.get() as f64, 0.0));
                }
                Ok(None) => skipped_video += 1,
                Ok(Some((before, after, gate))) => {
                    let saved = before.saturating_sub(after);
                    let effective = match gate {
                        Gate::Pass => saved,
                        Gate::NoGain => 0,
                        Gate::Reject => {
                            quality_fail += 1;
                            0
                        }
                        Gate::Error(m) => {
                            gate_errors.push(m);
                            0
                        }
                    };
                    samples.push((before as f64, effective as f64));
                    saved_exact += effective;
                }
            }
        }
        if skipped_video > 0 {
            notes.push(format!(".{}: {skipped_video} video(s) could not be sampled (clip cut failed or sample limit reached).", p.ext));
        }
        if !errors.is_empty() {
            let first = clip(&errors[0]);
            notes.push(format!(
                ".{}: {} of {} sample(s) could not be compressed and count as 0 saved ({first}).",
                p.ext,
                errors.len(),
                samples.len()
            ));
        }
        if !gate_errors.is_empty() {
            notes.push(format!(
                "quality check failed for {} sample(s) of .{}: {}",
                gate_errors.len(),
                p.ext,
                clip(&gate_errors[0])
            ));
        }
        let qpct = if samples.is_empty() { 0.0 } else { quality_fail as f32 / samples.len() as f32 * 100.0 };
        if qpct > QUALITY_NOTE_PCT {
            notes.push(format!(
                ".{}: {qpct:.0}% of the samples would be skipped by the quality check and count as 0 saved.",
                p.ext
            ));
        }
        quality_skipped.push((p.ext.clone(), qpct));
        let (low, high) = if samples.is_empty() {
            (0, 0)
        } else if !p.video && skipped_video == 0 && samples.len() == eligible_count {
            (saved_exact, saved_exact)
        } else {
            ratio_range(&samples, eligible_bytes)
        };
        let low = low.min(eligible_bytes);
        let high = high.clamp(low, eligible_bytes);
        by_ext.push((p.ext.clone(), low, high));
    }
    drop(scratch);
    let low = by_ext.iter().map(|e| e.1).sum();
    let high = by_ext.iter().map(|e| e.2).sum();
    Ok(Estimate { low, high, by_ext, notes, quality_skipped })
}

enum Gate {
    /// Cleared the size gate and the quality gate.
    Pass,
    /// Below `min_gain_pct` (or larger): the pipeline skips, 0 saved.
    NoGain,
    /// The quality check scored the sample too low.
    Reject,
    /// The quality check itself failed (decode/ffmpeg); counts 0 saved.
    Error(String),
}

fn clip(m: &str) -> String {
    m.chars().take(200).collect()
}

/// The pipeline's quality decision for one sample. A gate error is never a
/// pass. Cancellation propagates.
fn quality_gate(original: &Path, candidate: &Path, scratch: &Scratch, n: &str, s: &Settings) -> Result<Gate> {
    let heif = original.extension().is_some_and(|e| e.eq_ignore_ascii_case("heic") || e.eq_ignore_ascii_case("heif"));
    let views: Result<(PathBuf, PathBuf)> = if heif {
        let dir = scratch.path(&format!("heif-{n}"));
        (|| {
            std::fs::create_dir_all(&dir)?;
            let x = heif_png(original, &dir.join("o"))?.ok_or_else(|| Error::Tool("the original HEIC does not decode".into()))?;
            let y = heif_png(candidate, &dir.join("c"))?.ok_or_else(|| Error::Tool("the compressed HEIC does not decode".into()))?;
            Ok((x, y))
        })()
    } else {
        Ok((original.to_path_buf(), candidate.to_path_buf()))
    };
    let score = views.and_then(|(a, b)| quality::ssim(&a, &b));
    match score {
        Ok(score) => {
            let ok = if matches!(s.mode, Mode::Lossless) { score >= LOSSLESS_SSIM } else { quality::passes(score, s) };
            Ok(if ok { Gate::Pass } else { Gate::Reject })
        }
        Err(Error::Cancelled) => Err(Error::Cancelled),
        Err(e) => Ok(Gate::Error(e.to_string())),
    }
}

fn check_cancel() -> Result<()> {
    if cancel::is_cancelled() {
        Err(Error::Cancelled)
    } else {
        Ok(())
    }
}

/// The lower-case extension when the pipeline would process this file.
fn eligible_ext(f: &FileEntry, reg: &Registry, s: &Settings) -> Option<String> {
    let wanted = match f.kind {
        FileKind::Image => s.images,
        FileKind::Video => s.videos,
        FileKind::Raw => s.include_raw,
        FileKind::Sidecar | FileKind::Other => false,
    };
    if !wanted || f.size == 0 {
        return None;
    }
    let name = f.path.file_name()?.to_string_lossy();
    if name.starts_with('.') && name.contains(TEMP_MARKER) {
        return None;
    }
    let ext = f.path.extension()?.to_string_lossy().to_lowercase();
    reg.for_file(&ext, s)?;
    Some(ext)
}

/// Copies the first [`CLIP_SECS`] seconds, same container, no re-encoding.
fn cut_clip(input: &Path, out: &Path) -> Result<()> {
    let args: Vec<OsString> = vec![
        "-nostdin".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-y".into(),
        "-i".into(),
        abs(input).into_os_string(),
        "-t".into(),
        CLIP_SECS.to_string().into(),
        "-map".into(),
        "0".into(),
        "-c".into(),
        "copy".into(),
        abs(out).into_os_string(),
    ];
    let o = crate::tool::FFMPEG.run(&args)?;
    let len = std::fs::metadata(out).map(|m| m.len()).unwrap_or(0);
    if !o.status.success() || len == 0 {
        return Err(Error::Tool("could not cut a sample clip".to_string()));
    }
    Ok(())
}

/// Removes a file on drop.
struct TempPath(PathBuf);

impl Drop for TempPath {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

static SCRATCH: AtomicU64 = AtomicU64::new(0);

/// Private scratch directory, removed with everything in it on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn create(base: Option<&Path>) -> Result<Scratch> {
        let base = base.map(Path::to_path_buf).unwrap_or_else(std::env::temp_dir);
        let n = SCRATCH.fetch_add(1, Ordering::Relaxed);
        let dir = base.join(format!("squeeze-estimate-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        Ok(Scratch(dir))
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Tiny deterministic PRNG.
struct SplitMix64(u64);

impl SplitMix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

fn shuffle<T>(v: &mut [T], rng: &mut SplitMix64) {
    for i in (1..v.len()).rev() {
        let j = (rng.next() % (i as u64 + 1)) as usize;
        v.swap(i, j);
    }
}

fn fnv(s: &str) -> u64 {
    s.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3))
}

/// Low/high bytes saved for an extension from `(sampled bytes, saved bytes)`
/// samples: the byte-weighted ratio sum(saved)/sum(bytes) -/+ one standard
/// error (ratio estimator), or +/-25% relative for a single sample, clamped
/// to [0, 1] and scaled by `eligible_bytes`.
fn ratio_range(samples: &[(f64, f64)], eligible_bytes: u64) -> (u64, u64) {
    let n = samples.len() as f64;
    let sum_b: f64 = samples.iter().map(|x| x.0).sum();
    let ratio = samples.iter().map(|x| x.1).sum::<f64>() / sum_b;
    let (lo, hi) = if samples.len() == 1 {
        (ratio * (1.0 - SINGLE_SAMPLE_SPREAD), ratio * (1.0 + SINGLE_SAMPLE_SPREAD))
    } else {
        let resid: f64 = samples.iter().map(|x| (x.1 - ratio * x.0).powi(2)).sum();
        let se = (resid / (n * (n - 1.0))).sqrt() / (sum_b / n);
        (ratio - se, ratio + se)
    };
    let b = eligible_bytes as f64;
    ((lo.clamp(0.0, 1.0) * b).floor() as u64, (hi.clamp(0.0, 1.0) * b).floor() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weighted_ratio_beats_unweighted_on_mixed_sizes() {
        // Samples: a small file saving 50% and a big one saving 10%.
        let samples = [(1_000.0, 500.0), (100_000.0, 10_000.0)];
        // Population: those two plus another big 10% file.
        let eligible = 201_000u64;
        let real = 20_500.0;
        let (lo, hi) = ratio_range(&samples, eligible);
        let mid = (lo + hi) as f64 / 2.0;
        let unweighted = 0.3 * eligible as f64;
        assert!((mid - real).abs() < (unweighted - real).abs() / 5.0, "mid {mid}");
        assert!(lo <= hi && hi <= eligible);
        let (l1, h1) = ratio_range(&[(1000.0, 400.0)], 10_000);
        assert_eq!((l1, h1), (3000, 5000));
    }
}
