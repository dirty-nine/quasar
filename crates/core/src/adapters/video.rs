//! Video via `ffmpeg`/`ffprobe`: same codec, same container, same
//! resolution/frame rate; all audio, subtitle and (where the container
//! allows) data/attachment streams are copied untouched. Metadata is never
//! stripped here.

use super::{abs, os, require_exists, run_checked, Staged};
use crate::compressor::{Compressor, TechniqueInfo};
use crate::tool::{FFMPEG, FFPROBE};
use crate::{Error, Mode, Result, Settings, SkipReason};
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::Path;
use crate::cancel;
use std::cell::Cell;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;


const ALL_TECHNIQUES: [&str; 8] = [
    "video.x264",
    "video.x265",
    "video.nvenc",
    "video.qsv",
    "video.amf",
    "video.upgrade_hevc",
    "video.av1",
    "video.vp9",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HwEncoder {
    Nvenc,
    QuickSync,
    Amf,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamKind {
    Video,
    Audio,
    Subtitle,
    Data,
    Attachment,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VideoInfo {
    /// Codec of the primary (first non-cover-art) video stream.
    pub codec: String,
    pub width: u32,
    pub height: u32,
    /// Average frame rate of the primary video stream.
    pub fps: f32,
    pub streams: Vec<StreamKind>,
    pub pix_fmt: String,
    pub duration: f64,
    /// True when the frame rate is not constant.
    pub vfr: bool,
    /// Display rotation in degrees, normalised to 0..360.
    pub rotation: i32,
    /// Index of the primary video stream among all video streams.
    pub video_ordinal: usize,
    /// Colour description of the primary video stream (ffprobe names, e.g.
    /// `bt2020`, `arib-std-b67` (HLG), `smpte2084` (PQ), `bt2020nc`, `tv`);
    /// `None` when absent or "unknown".
    pub color_primaries: Option<String>,
    pub color_transfer: Option<String>,
    pub color_space: Option<String>,
    pub color_range: Option<String>,
}

fn parse_rate(s: &str) -> f64 {
    match s.split_once('/') {
        Some((n, d)) => {
            let (n, d) = (n.parse::<f64>().unwrap_or(0.0), d.parse::<f64>().unwrap_or(0.0));
            if d == 0.0 {
                0.0
            } else {
                n / d
            }
        }
        None => s.parse().unwrap_or(0.0),
    }
}

/// Reads codec, size, frame rate and stream layout with `ffprobe`.
pub fn probe(path: &Path) -> Result<VideoInfo> {
    let path = abs(path);
    let mut a = os(&["-v", "error", "-show_streams", "-show_format", "-of", "json"]);
    a.push(path.clone().into());
    let out = run_checked(&FFPROBE, &a)?;
    let v: serde_json::Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| Error::Tool(format!("could not parse ffprobe output: {e}")))?;
    let streams = v["streams"].as_array().cloned().unwrap_or_default();
    let mut kinds = Vec::new();
    let mut primary: Option<(usize, &serde_json::Value)> = None;
    let mut video_n = 0usize;
    for s in &streams {
        let kind = match s["codec_type"].as_str().unwrap_or("") {
            "video" => StreamKind::Video,
            "audio" => StreamKind::Audio,
            "subtitle" => StreamKind::Subtitle,
            "attachment" => StreamKind::Attachment,
            _ => StreamKind::Data,
        };
        if kind == StreamKind::Video {
            let cover = s["disposition"]["attached_pic"].as_i64().unwrap_or(0) == 1;
            if primary.is_none() && !cover {
                primary = Some((video_n, s));
            }
            video_n += 1;
        }
        kinds.push(kind);
    }
    let (ordinal, p) = primary
        .ok_or_else(|| Error::Tool(format!("no video stream found in {}", path.display())))?;
    let avg = parse_rate(p["avg_frame_rate"].as_str().unwrap_or("0/0"));
    let real = parse_rate(p["r_frame_rate"].as_str().unwrap_or("0/0"));
    let vfr = avg > 0.0 && real > 0.0 && (avg - real).abs() / real > 0.005;
    let mut rotation = p["tags"]["rotate"].as_str().and_then(|r| r.parse::<i32>().ok()).unwrap_or(0);
    if let Some(sd) = p["side_data_list"].as_array() {
        for d in sd {
            if let Some(r) = d["rotation"].as_f64() {
                rotation = r.round() as i32;
            }
        }
    }
    Ok(VideoInfo {
        codec: p["codec_name"].as_str().unwrap_or("").to_string(),
        width: p["width"].as_u64().unwrap_or(0) as u32,
        height: p["height"].as_u64().unwrap_or(0) as u32,
        fps: (if avg > 0.0 { avg } else { real }) as f32,
        streams: kinds,
        pix_fmt: p["pix_fmt"].as_str().unwrap_or("").to_string(),
        duration: v["format"]["duration"].as_str().and_then(|d| d.parse().ok()).unwrap_or(0.0),
        vfr,
        rotation: ((rotation % 360) + 360) % 360,
        video_ordinal: ordinal,
        color_primaries: colour_tag(&p["color_primaries"]),
        color_transfer: colour_tag(&p["color_transfer"]),
        color_space: colour_tag(&p["color_space"]),
        color_range: colour_tag(&p["color_range"]),
    })
}

/// An ffprobe colour field; absent, empty and "unknown"/"unspecified" are `None`.
fn colour_tag(v: &serde_json::Value) -> Option<String> {
    v.as_str().filter(|s| !s.is_empty() && !matches!(*s, "unknown" | "unspecified" | "reserved")).map(str::to_string)
}

/// How long the 1-frame hardware trial encode may take before the encoder
/// is considered unavailable (a hung driver must not hang the run).
pub const HW_TRIAL_TIMEOUT: Duration = Duration::from_secs(15);

static TRIAL_TIMEOUT_MS: AtomicU64 = AtomicU64::new(HW_TRIAL_TIMEOUT.as_millis() as u64);

/// Test hook: overrides [`HW_TRIAL_TIMEOUT`] for this process.
#[doc(hidden)]
pub fn set_hw_trial_timeout_for_tests(d: Duration) {
    TRIAL_TIMEOUT_MS.store(d.as_millis() as u64, Ordering::SeqCst);
}

fn trial_timeout() -> Duration {
    Duration::from_millis(TRIAL_TIMEOUT_MS.load(Ordering::SeqCst))
}

/// A value computed once and cached, except when the computation was cut
/// short by a cancel (then the next caller computes it again).
fn cached<T: Clone>(slot: &Mutex<Option<T>>, compute: impl FnOnce() -> T) -> T {
    if let Some(v) = slot.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        return v.clone();
    }
    let v = compute();
    if !cancel::is_cancelled() {
        *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(v.clone());
    }
    v
}

/// `ffmpeg -encoders` output, fetched once.
fn encoder_list() -> String {
    static LIST: Mutex<Option<String>> = Mutex::new(None);
    cached(&LIST, || match FFMPEG.run(&os(&["-hide_banner", "-encoders"])) {
        Ok(o) => String::from_utf8_lossy(&o.stdout).into_owned(),
        Err(_) => String::new(),
    })
}

fn has_encoder(name: &str) -> bool {
    encoder_list().lines().any(|l| l.split_whitespace().nth(1) == Some(name))
}

/// True if a 1-frame trial encode with `encoder` succeeds within
/// [`HW_TRIAL_TIMEOUT`]. Cached; a timeout is cached as "unavailable", a
/// cancelled trial is not cached.
fn trial_encode(encoder: &'static str) -> bool {
    static CACHE: OnceLock<Mutex<HashMap<&'static str, bool>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(&r) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(encoder) {
        return r;
    }
    let ok = has_encoder(encoder)
        && FFMPEG
            .run_with_timeout(
                &os(&[
                    "-nostdin", "-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i",
                    "color=c=black:s=256x256:r=25:d=0.2", "-frames:v", "1", "-pix_fmt", "yuv420p",
                    "-c:v", encoder, "-f", "null", "-",
                ]),
                trial_timeout(),
            )
            .map(|o| o.status.success())
            .unwrap_or(false);
    if !cancel::is_cancelled() {
        cache.lock().unwrap_or_else(|e| e.into_inner()).insert(encoder, ok);
    }
    ok
}

fn hw_names(hw: HwEncoder) -> (&'static str, &'static str) {
    match hw {
        HwEncoder::Nvenc => ("h264_nvenc", "hevc_nvenc"),
        HwEncoder::QuickSync => ("h264_qsv", "hevc_qsv"),
        HwEncoder::Amf => ("h264_amf", "hevc_amf"),
        HwEncoder::None => ("", ""),
    }
}

/// Hardware encoders that are listed by ffmpeg AND pass a 1-frame trial
/// encode, in preference order; `[None]` when there are none. Cached.
pub fn detect_hw_encoders() -> Vec<HwEncoder> {
    static HW: Mutex<Option<Vec<HwEncoder>>> = Mutex::new(None);
    cached(&HW, || {
        let found: Vec<HwEncoder> = [HwEncoder::Nvenc, HwEncoder::QuickSync, HwEncoder::Amf]
            .into_iter()
            .filter(|&h| {
                let (a, b) = hw_names(h);
                trial_encode(a) || trial_encode(b)
            })
            .collect();
        if found.is_empty() {
            vec![HwEncoder::None]
        } else {
            found
        }
    })
}

/// True when at least one hardware encoder passed its trial encode.
pub fn hw_encoder_available() -> bool {
    detect_hw_encoders().iter().any(|&h| h != HwEncoder::None)
}

thread_local! {
    static THREAD_CAP: Cell<Option<usize>> = const { Cell::new(None) };
}

/// Runs `f` with software encodes (x264/x265) on this thread limited to
/// `threads` encoder threads (`-threads`, x265 `pools`), so several encodes
/// in parallel do not oversubscribe the CPU. The scheduler uses this.
pub fn with_encoder_threads<R>(threads: usize, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<usize>);
    impl Drop for Restore {
        fn drop(&mut self) {
            THREAD_CAP.with(|c| c.set(self.0));
        }
    }
    let _restore = Restore(THREAD_CAP.with(|c| c.replace(Some(threads.max(1)))));
    f()
}

/// The encoder thread cap set by [`with_encoder_threads`] on this thread.
pub fn encoder_threads() -> Option<usize> {
    THREAD_CAP.with(|c| c.get())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    H264,
    Hevc,
    Av1,
    Vp9,
}

impl Target {
    fn from_codec(c: &str) -> Result<Target> {
        match c {
            "h264" => Ok(Target::H264),
            "hevc" => Ok(Target::Hevc),
            "av1" => Ok(Target::Av1),
            "vp9" => Ok(Target::Vp9),
            other => Err(Error::skip(
                SkipReason::Unsupported,
                format!("video codec `{other}` cannot be re-encoded in the same container; the file is left as it is"),
            )),
        }
    }
    fn codec_name(self) -> &'static str {
        match self {
            Target::H264 => "h264",
            Target::Hevc => "hevc",
            Target::Av1 => "av1",
            Target::Vp9 => "vp9",
        }
    }
    fn sw_technique(self) -> &'static str {
        match self {
            Target::H264 => "video.x264",
            Target::Hevc => "video.x265",
            Target::Av1 => "video.av1",
            Target::Vp9 => "video.vp9",
        }
    }
    fn sw_encoder(self) -> Option<&'static str> {
        let cands: &[&'static str] = match self {
            Target::H264 => &["libx264"],
            Target::Hevc => &["libx265"],
            Target::Av1 => &["libsvtav1", "libaom-av1"],
            Target::Vp9 => &["libvpx-vp9"],
        };
        cands.iter().copied().find(|e| has_encoder(e))
    }
}

/// Which software technique runs for a source codec, or why none can.
pub fn technique_for(src_codec: &str, s: &Settings) -> Result<&'static str> {
    let t = Target::from_codec(src_codec)?;
    let id = t.sw_technique();
    if s.technique_enabled(id) {
        Ok(id)
    } else {
        Err(Error::skip(SkipReason::Unsupported, format!("technique `{id}` is not enabled in the settings")))
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Enc {
    Hw(HwEncoder),
    Sw,
}

fn crf_for(mode: &Mode) -> u32 {
    match mode {
        Mode::Lossless => 0,
        Mode::VisuallyLossless => 20,
        // Slider 0..100 -> CRF 32..18.
        Mode::Lossy { quality } => {
            let q = (*quality).min(100) as f32;
            (32.0 - q / 100.0 * 14.0).round() as u32
        }
    }
}

const HEVC_OK_EXT: [&str; 3] = ["mp4", "mov", "mkv"];

/// Encoders to try, best first, for a target. Empty if none may run.
fn encoder_chain(t: Target, info: &VideoInfo, s: &Settings, lossless: bool) -> Vec<Enc> {
    let mut v = Vec::new();
    let hw_ok = !lossless
        && matches!(t, Target::H264 | Target::Hevc)
        && info.pix_fmt == "yuv420p";
    if hw_ok {
        for h in detect_hw_encoders() {
            let id = match h {
                HwEncoder::Nvenc => "video.nvenc",
                HwEncoder::QuickSync => "video.qsv",
                HwEncoder::Amf => "video.amf",
                HwEncoder::None => continue,
            };
            let (a, b) = hw_names(h);
            let name = if t == Target::H264 { a } else { b };
            if s.technique_enabled(id) && trial_encode(name) {
                v.push(Enc::Hw(h));
            }
        }
    }
    if s.technique_enabled(t.sw_technique()) && t.sw_encoder().is_some() {
        v.push(Enc::Sw);
    }
    v
}

fn enc_args(t: Target, enc: Enc, mode: &Mode, ordinal: usize, ext: &str, threads: Option<usize>) -> Vec<OsString> {
    let crf = crf_for(mode);
    let lossless = matches!(mode, Mode::Lossless);
    // Smallest takes the slower settings that make smaller files.
    let strong = matches!(mode, Mode::Lossy { .. });
    let pick = |slow: &'static str, fast: &'static str| if strong { slow } else { fast };
    let mut a: Vec<String> = Vec::new();
    let cv = format!("-c:v:{ordinal}");
    match enc {
        Enc::Hw(h) => {
            let (n264, n265) = hw_names(h);
            let name = if t == Target::H264 { n264 } else { n265 };
            let q = (crf + 3).to_string();
            // AMD's encoder spends far more bits than the others at the same
            // number: at 23 it made phone screen recordings 40% to 200% bigger.
            let amf = (crf + if t == Target::H264 { 10 } else { 8 }).to_string();
            a.extend([cv, name.into()]);
            match h {
                HwEncoder::Nvenc => a.extend(
                    ["-preset", pick("p5", "p1"), "-rc", "vbr", "-cq", &q, "-b:v", "0"].map(String::from),
                ),
                HwEncoder::QuickSync => {
                    a.extend(["-preset", pick("medium", "veryfast"), "-global_quality", &q].map(String::from))
                }
                _ => a.extend(
                    ["-rc", "cqp", "-qp_i", &amf, "-qp_p", &amf, "-qp_b", &amf, "-quality", pick("quality", "speed")]
                        .map(String::from),
                ),
            }
        }
        Enc::Sw => {
            let name = t.sw_encoder().unwrap_or("libx264");
            a.extend([cv, name.into()]);
            let scaled = |k: f32| ((crf as f32) * k).round().to_string();
            match name {
                "libx264" => {
                    a.extend(["-preset", pick("medium", "veryfast"), "-crf", &crf.to_string()].map(String::from));
                    if let Some(n) = threads {
                        a.extend(["-threads".into(), n.to_string()]);
                    }
                }
                "libx265" => {
                    a.extend(["-preset", pick("medium", "veryfast"), "-crf", &crf.to_string()].map(String::from));
                    let mut p = if lossless { "log-level=error:lossless=1" } else { "log-level=error" }.to_string();
                    if let Some(n) = threads {
                        a.extend(["-threads".into(), n.to_string()]);
                        p.push_str(&format!(":pools={n}"));
                    }
                    a.extend(["-x265-params".into(), p]);
                }
                "libsvtav1" => a.extend(["-preset", "6", "-crf", &scaled(1.4)].map(String::from)),
                "libaom-av1" => a.extend(
                    ["-b:v", "0", "-cpu-used", "6", "-row-mt", "1", "-crf", &scaled(1.4)].map(String::from),
                ),
                _ => a.extend(
                    ["-b:v", "0", "-row-mt", "1", "-deadline", "good", "-cpu-used", "2", "-crf", &scaled(1.5)]
                        .map(String::from),
                ),
            }
        }
    }
    if t == Target::Hevc && matches!(ext, "mp4" | "mov") {
        a.extend([format!("-tag:v:{ordinal}"), "hvc1".into()]);
    }
    a.iter().map(OsString::from).collect()
}

/// `-fps_mode passthrough` (ffmpeg >= 5.1) or `-vsync 0`: never duplicate or
/// drop frames, so variable frame rate stays variable.
fn vsync_args() -> Vec<OsString> {
    static NEW: Mutex<Option<bool>> = Mutex::new(None);
    let new = cached(&NEW, || {
        let Ok(o) = FFMPEG.run(&os(&["-version"])) else { return true };
        let text = String::from_utf8_lossy(&o.stdout).into_owned();
        let ver = text.split_whitespace().nth(2).unwrap_or("");
        let mut it = ver.trim_start_matches('n').split(|c: char| !c.is_ascii_digit());
        match (it.next().and_then(|x| x.parse::<u32>().ok()), it.next().and_then(|x| x.parse::<u32>().ok())) {
            (Some(maj), Some(min)) => (maj, min) >= (5, 1),
            (Some(maj), None) => maj >= 6,
            _ => true,
        }
    });
    if new {
        os(&["-fps_mode", "passthrough"])
    } else {
        os(&["-vsync", "0"])
    }
}

fn count(kinds: &[StreamKind], k: StreamKind) -> usize {
    kinds.iter().filter(|&&x| x == k).count()
}

/// Checks the staged output against the source; any difference is an error.
fn verify(src: &VideoInfo, out: &VideoInfo, expect_codec: &str, tmp: &Path, input: &Path) -> Result<()> {
    let bad = |m: String| Err(Error::Tool(format!("output verification failed: {m}")));
    if out.codec != expect_codec {
        return bad(format!("codec is `{}`, expected `{expect_codec}`", out.codec));
    }
    for k in [StreamKind::Video, StreamKind::Audio, StreamKind::Subtitle] {
        if count(&src.streams, k) != count(&out.streams, k) {
            return bad(format!(
                "{k:?} stream count changed ({} -> {})",
                count(&src.streams, k),
                count(&out.streams, k)
            ));
        }
    }
    if (src.width, src.height) != (out.width, out.height) {
        return bad(format!("resolution changed ({}x{} -> {}x{})", src.width, src.height, out.width, out.height));
    }
    if src.duration > 0.0 && out.duration > 0.0 && (src.duration - out.duration).abs() > 0.5 {
        return bad(format!("duration changed ({:.2}s -> {:.2}s)", src.duration, out.duration));
    }
    if src.rotation != out.rotation {
        return bad(format!("rotation changed ({} -> {})", src.rotation, out.rotation));
    }
    if src.pix_fmt != out.pix_fmt {
        return bad(format!("pixel format changed (`{}` -> `{}`)", src.pix_fmt, out.pix_fmt));
    }
    // A lost or changed colour description (an HDR/HLG clip tagged as SDR,
    // a full-range clip as limited) changes how it looks; SSIM on decoded
    // frames does not notice. Only what the source declares is checked.
    for (what, a, b) in [
        ("colour primaries", &src.color_primaries, &out.color_primaries),
        ("transfer characteristics", &src.color_transfer, &out.color_transfer),
        ("colour matrix", &src.color_space, &out.color_space),
        ("colour range", &src.color_range, &out.color_range),
    ] {
        if a.is_some() && a != b {
            return bad(format!(
                "{what} changed (`{}` -> `{}`)",
                a.as_deref().unwrap_or("none"),
                b.as_deref().unwrap_or("none")
            ));
        }
    }
    if src.vfr {
        same_frames(video_packets(input)?, video_packets(tmp)?, || decoded_frames(input))?;
    } else if (src.fps - out.fps).abs() > 0.01 * src.fps.max(1.0) {
        return bad(format!("frame rate changed ({} -> {})", src.fps, out.fps));
    }
    Ok(())
}

/// Phone recordings can hold a few packets that never decode to a picture,
/// and the encoder rightly leaves those out. So when the packet counts
/// differ, the source's decoded frames are counted before calling it a loss.
fn same_frames(src_packets: u64, out_packets: u64, src_decoded: impl FnOnce() -> Result<u64>) -> Result<()> {
    if src_packets == out_packets {
        return Ok(());
    }
    let frames = src_decoded()?;
    if frames == out_packets {
        return Ok(());
    }
    Err(Error::Tool(format!("output verification failed: frame count changed ({frames} -> {out_packets})")))
}

fn decoded_frames(p: &Path) -> Result<u64> {
    let mut a = os(&["-v", "error", "-select_streams", "v:0", "-count_frames", "-show_entries",
        "stream=nb_read_frames", "-of", "csv=p=0"]);
    a.push(p.into());
    let out = run_checked(&FFPROBE, &a)?;
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .trim_end_matches(',')
        .parse()
        .map_err(|_| Error::Tool("could not count video frames".to_string()))
}

fn video_packets(p: &Path) -> Result<u64> {
    let mut a = os(&["-v", "error", "-select_streams", "v:0", "-count_packets", "-show_entries",
        "stream=nb_read_packets", "-of", "csv=p=0"]);
    a.push(p.into());
    let out = run_checked(&FFPROBE, &a)?;
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .trim_end_matches(',')
        .parse()
        .map_err(|_| Error::Tool("could not count video frames".to_string()))
}

pub struct VideoCompressor;

impl Compressor for VideoCompressor {
    fn id(&self) -> &'static str {
        "video"
    }

    fn supports(&self, ext: &str, _mode: &Mode) -> bool {
        matches!(ext, "mp4" | "mov" | "mkv" | "avi" | "webm")
    }

    fn techniques(&self) -> Vec<TechniqueInfo> {
        let t = |id, label, why, why_not, risk, savings, lossy| TechniqueInfo {
            id,
            label,
            kinds: vec!["video"],
            why,
            why_not,
            risk,
            typical_savings: savings,
            lossy,
        };
        vec![
            t("video.x264", "H.264 re-encode (x264)", "Re-encodes H.264 at a constant quality; audio, subtitles, size and frame rate are kept.", "Little to gain on already tightly compressed files.", "Low; slightly softer detail at lower quality settings.", "20-60%", true),
            t("video.x265", "HEVC re-encode (x265)", "Re-encodes HEVC at a constant quality; audio, subtitles, size and frame rate are kept.", "Slow; little to gain on already tight files.", "Low; slightly softer detail at lower quality settings.", "20-50%", true),
            t("video.nvenc", "NVIDIA NVENC", "Hardware encoding on NVIDIA GPUs: much faster.", "Larger files than x264/x265 at the same quality.", "Low.", "10-40%", true),
            t("video.qsv", "Intel Quick Sync", "Hardware encoding on Intel GPUs: much faster.", "Larger files than x264/x265 at the same quality.", "Low.", "10-40%", true),
            t("video.amf", "AMD AMF", "Hardware encoding on AMD GPUs: much faster.", "Larger files than x264/x265 at the same quality.", "Low.", "10-40%", true),
            t("video.upgrade_hevc", "Upgrade H.264 to HEVC", "HEVC is typically 30-50% smaller than H.264 at the same quality.", "Older players and some editors cannot play HEVC; the codec changes.", "Medium: compatibility.", "30-50%", true),
            t("video.av1", "AV1 re-encode", "Re-encodes AV1 sources at constant quality.", "Very slow.", "Low.", "10-40%", true),
            t("video.vp9", "VP9 re-encode", "Re-encodes VP9 sources at constant quality.", "Slow.", "Low.", "10-40%", true),
        ]
    }

    fn compress(&self, input: &Path, output: &Path, s: &Settings) -> Result<()> {
        let (input, output) = (&abs(input), &abs(output));
        require_exists(input)?;
        if !ALL_TECHNIQUES.iter().any(|t| s.technique_enabled(t)) {
            return Err(Error::skip(SkipReason::Unsupported, "video techniques are not enabled in the settings"));
        }
        let ext = output
            .extension()
            .map(|e| e.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        let src = probe(input)?;
        let source_target = Target::from_codec(&src.codec)?;
        let lossless = matches!(s.mode, Mode::Lossless);
        if lossless && !matches!(source_target, Target::H264 | Target::Hevc) {
            return Err(Error::skip(
                SkipReason::Unsupported,
                format!("lossless video mode needs H.264 or HEVC, but the source is `{}`", src.codec),
            ));
        }
        if !lossless && src.pix_fmt.is_empty() {
            return Err(Error::Tool("could not determine the source pixel format".to_string()));
        }

        // Choose the target codec: upgrade only if asked, allowed and runnable.
        let mut target = source_target;
        let mut chain = encoder_chain(source_target, &src, s, lossless);
        if s.video_codec_upgrade
            && !lossless
            && source_target == Target::H264
            && HEVC_OK_EXT.contains(&ext.as_str())
            && s.technique_enabled("video.upgrade_hevc")
        {
            let up = encoder_chain(Target::Hevc, &src, s, false);
            if !up.is_empty() {
                target = Target::Hevc;
                chain = up;
            }
        }
        if chain.is_empty() {
            return Err(Error::Tool(format!(
                "no enabled encoder is available for `{}` video (techniques disabled or encoder missing)",
                target.codec_name()
            )));
        }

        let mut plan: Vec<(Target, Enc)> = chain.into_iter().map(|e| (target, e)).collect();
        // Long videos: try a few short pieces first, so an hour is not spent
        // on a result that would be thrown away.
        if !lossless && src.duration >= TRIAL_MIN_SECONDS {
            if target != source_target {
                plan.extend(encoder_chain(source_target, &src, s, false).into_iter().map(|e| (source_target, e)));
            }
            // With a graphics card, do not fall back to a many-times-slower encode.
            if plan.iter().any(|(_, e)| matches!(e, Enc::Hw(_))) {
                plan.retain(|(_, e)| matches!(e, Enc::Hw(_)));
            }
            plan = vec![self.first_worth_encoding(input, output, &src, &plan, s, &ext)?];
        }

        let mut last: Option<Error> = None;
        for (target, enc) in plan {
            match self.encode_once(input, output, &src, target, enc, s, &ext) {
                Ok(()) => return Ok(()),
                Err(e) => last = Some(e),
            }
        }
        Err(last.unwrap())
    }
}

/// Videos shorter than this are simply encoded.
const TRIAL_MIN_SECONDS: f64 = 30.0;
const TRIAL_PIECE_SECONDS: &str = "2";
const TRIAL_POSITIONS: [f64; 3] = [0.2, 0.5, 0.8];

impl VideoCompressor {
    /// The first choice in `plan` whose trial pieces pass the size and quality
    /// gates; a skip when none do. A trial that cannot run counts as a pass,
    /// so the full encode still gets its chance (and reports the real error).
    fn first_worth_encoding(
        &self,
        input: &Path,
        output: &Path,
        src: &VideoInfo,
        plan: &[(Target, Enc)],
        s: &Settings,
        ext: &str,
    ) -> Result<(Target, Enc)> {
        let _busy = crate::activity::Guard::new("Testing a video");
        let mut reason = SkipReason::NotSmaller;
        for &(target, enc) in plan {
            match self.trial(input, output, src, target, enc, s, ext) {
                Ok(None) | Err(Error::Tool(_)) => return Ok((target, enc)),
                Ok(Some(r)) => reason = r,
                Err(e) => return Err(e),
            }
        }
        Err(Error::skip(reason, "a short trial shows this video would not get smaller at this quality"))
    }

    /// Encodes three short pieces; `Some` is why the whole video would be skipped.
    #[allow(clippy::too_many_arguments)]
    fn trial(
        &self,
        input: &Path,
        output: &Path,
        src: &VideoInfo,
        target: Target,
        enc: Enc,
        s: &Settings,
        ext: &str,
    ) -> Result<Option<SkipReason>> {
        let (mut before, mut after, mut score) = (0u64, 0u64, 0f32);
        let size = |p: &Path| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
        for position in TRIAL_POSITIONS {
            let piece = Staged::new(output, "video");
            let encoded = Staged::new(output, "video");
            let mut cut = os(&["-nostdin", "-hide_banner", "-loglevel", "error", "-noautorotate", "-ss"]);
            cut.push(format!("{:.3}", src.duration * position).into());
            cut.extend(os(&["-t", TRIAL_PIECE_SECONDS, "-i"]));
            cut.push(input.into());
            // `make_zero`: a copied piece starts at the keyframe before the seek
            // point. Keep those frames visible, so the re-encode covers exactly
            // the same frames as the bytes it is compared with.
            cut.extend(os(&["-map", &format!("0:v:{}", src.video_ordinal), "-c", "copy", "-avoid_negative_ts", "make_zero"]));
            cut.push(piece.path().into());
            run_checked(&FFMPEG, &cut)?;

            let mut a = os(&["-nostdin", "-hide_banner", "-loglevel", "error", "-noautorotate", "-i"]);
            a.push(piece.path().into());
            a.extend(enc_args(target, enc, &s.mode, 0, ext, encoder_threads()));
            a.extend(os(&["-pix_fmt", &src.pix_fmt]));
            a.extend(vsync_args());
            a.push(encoded.path().into());
            run_checked(&FFMPEG, &a)?;

            before += size(piece.path());
            after += size(encoded.path());
            if !s.quick {
                score += crate::quality::ssim(piece.path(), encoded.path())?;
            }
        }
        Ok(if before == 0 || after == 0 {
            None
        } else if !crate::pipeline::passes_size_gate(before, after, s) {
            Some(SkipReason::NotSmaller)
        } else if !s.quick && !crate::quality::passes(score / TRIAL_POSITIONS.len() as f32, s) {
            Some(SkipReason::QualityBelowThreshold)
        } else {
            None
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_once(
        &self,
        input: &Path,
        output: &Path,
        src: &VideoInfo,
        target: Target,
        enc: Enc,
        s: &Settings,
        ext: &str,
    ) -> Result<()> {
        let has_extra = src.streams.iter().any(|k| matches!(k, StreamKind::Data | StreamKind::Attachment));
        let attempts: Vec<Vec<&str>> = if has_extra {
            vec![vec!["-map", "0"], vec!["-map", "0", "-map", "-0:d", "-map", "-0:t"]]
        } else {
            vec![vec!["-map", "0"]]
        };
        let mut last: Option<Error> = None;
        for maps in attempts {
            let staged = Staged::new(output, "video");
            let mut a: Vec<OsString> = os(&["-nostdin", "-hide_banner", "-loglevel", "error", "-noautorotate", "-i"]);
            a.push(input.into());
            a.extend(os(&maps));
            a.extend(os(&["-c", "copy", "-c:a", "copy", "-c:s", "copy", "-map_metadata", "0", "-map_chapters", "0"]));
            a.extend(enc_args(target, enc, &s.mode, src.video_ordinal, ext, encoder_threads()));
            a.extend(os(&["-pix_fmt", &src.pix_fmt]));
            a.extend(vsync_args());
            if matches!(ext, "mp4" | "mov") {
                a.extend(os(&["-movflags", "+use_metadata_tags"]));
            }
            let (_busy, report) = crate::activity::Guard::with_progress("Shrinking a video", src.duration);
            a.extend(os(&["-nostats", "-progress"]));
            a.push(report.into());
            a.push(staged.path().into());
            if let Err(e) = run_checked(&FFMPEG, &a) {
                last = Some(e);
                continue;
            }
            let out_info = probe(staged.path())?;
            verify(src, &out_info, target.codec_name(), staged.path(), input)?;
            return staged.commit();
        }
        Err(last.unwrap())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn hardware_encoding_uses_the_fastest_amd_setting() {
        let a = super::enc_args(super::Target::H264, super::Enc::Hw(super::HwEncoder::Amf), &crate::Mode::VisuallyLossless, 0, "mp4", None);
        assert!(a.windows(2).any(|w| w[0] == "-quality" && w[1] == "speed"), "{a:?}");
    }

    use super::*;

    fn strs(v: Vec<OsString>) -> Vec<String> {
        v.into_iter().map(|s| s.to_string_lossy().into_owned()).collect()
    }

    fn after<'a>(v: &'a [String], k: &str) -> Option<&'a str> {
        v.iter().position(|x| x == k).map(|i| v[i + 1].as_str())
    }

    fn info() -> VideoInfo {
        VideoInfo {
            codec: "hevc".into(),
            width: 16,
            height: 16,
            fps: 30.0,
            streams: vec![StreamKind::Video],
            pix_fmt: "yuv420p10le".into(),
            duration: 1.0,
            vfr: false,
            rotation: 0,
            video_ordinal: 0,
            color_primaries: Some("bt2020".into()),
            color_transfer: Some("arib-std-b67".into()),
            color_space: Some("bt2020nc".into()),
            color_range: Some("tv".into()),
        }
    }

    #[test]
    fn a_changed_or_lost_colour_description_fails_verification() {
        let src = info();
        let p = Path::new("unused");
        assert!(verify(&src, &info(), "hevc", p, p).is_ok());
        type Change = fn(&mut VideoInfo);
        let cases: [(&str, Change); 5] = [
            ("transfer characteristics", |o| o.color_transfer = None),
            ("transfer characteristics", |o| o.color_transfer = Some("bt709".into())),
            ("colour primaries", |o| o.color_primaries = Some("bt709".into())),
            ("colour matrix", |o| o.color_space = None),
            ("colour range", |o| o.color_range = Some("pc".into())),
        ];
        for (what, change) in cases {
            let mut out = info();
            change(&mut out);
            let e = verify(&src, &out, "hevc", p, p).unwrap_err().to_string();
            assert!(e.contains(what), "{e}");
        }
        // An untagged source accepts whatever the encoder writes.
        let mut plain = info();
        (plain.color_primaries, plain.color_transfer, plain.color_space, plain.color_range) = (None, None, None, None);
        assert!(verify(&plain, &info(), "hevc", p, p).is_ok());
        assert_eq!(colour_tag(&serde_json::json!("unknown")), None);
        assert_eq!(colour_tag(&serde_json::json!("smpte2084")).as_deref(), Some("smpte2084"));
    }

    #[test]
    fn thread_cap_reaches_x264_and_x265() {
        if !has_encoder("libx264") || !has_encoder("libx265") {
            eprintln!("SKIPPED: ffmpeg with libx264 and libx265 not available");
            return;
        }
        let m = Mode::VisuallyLossless;
        let a = strs(enc_args(Target::H264, Enc::Sw, &m, 0, "mp4", Some(3)));
        assert_eq!(after(&a, "-threads"), Some("3"));
        let a = strs(enc_args(Target::Hevc, Enc::Sw, &m, 0, "mkv", Some(2)));
        assert_eq!(after(&a, "-threads"), Some("2"));
        assert!(after(&a, "-x265-params").unwrap().contains(":pools=2"));
        let a = strs(enc_args(Target::H264, Enc::Sw, &m, 0, "mp4", None));
        assert!(!a.iter().any(|x| x == "-threads"));
    }

    #[test]
    fn encoder_thread_scope_nests_and_restores() {
        assert_eq!(encoder_threads(), None);
        with_encoder_threads(0, || {
            assert_eq!(encoder_threads(), Some(1));
            with_encoder_threads(4, || assert_eq!(encoder_threads(), Some(4)));
            assert_eq!(encoder_threads(), Some(1));
        });
        assert_eq!(encoder_threads(), None);
    }

    #[test]
    fn a_long_video_that_cannot_shrink_is_never_fully_encoded() {
        if !has_encoder("libx264") {
            eprintln!("SKIPPED: ffmpeg with libx264 not available");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let (src, out) = (dir.path().join("tight.mp4"), dir.path().join("out.mp4"));
        let mut a = os(&["-v", "error", "-f", "lavfi", "-i", "testsrc2=s=320x240:r=30:d=40",
            "-c:v", "libx264", "-preset", "veryfast", "-crf", "40", "-pix_fmt", "yuv420p"]);
        a.push((&src).into());
        run_checked(&FFMPEG, &a).unwrap();
        // Software only, so the result does not depend on this PC's graphics card.
        let s = Settings {
            mode: Mode::VisuallyLossless,
            enabled_techniques: vec!["video.x264".into()],
            ..Settings::default()
        };
        let (r, runs) = crate::tool::record::runs(|| VideoCompressor.compress(&src, &out, &s));
        assert!(matches!(r, Err(Error::Skip(_, _))), "{r:?}");
        let full = runs.iter().filter(|(_, a)| a.iter().any(|x| x == "-map_metadata")).count();
        assert_eq!(full, 0, "the whole video was encoded although a short trial shows it cannot shrink");
    }

    #[test]
    fn source_packets_that_hold_no_picture_are_not_lost_frames() {
        let never = || -> Result<u64> { panic!("decoding is only needed when the counts differ") };
        assert!(same_frames(100, 100, never).is_ok());
        // A phone recording: 100 packets, 98 of them decode, all 98 kept.
        assert!(same_frames(100, 98, || Ok(98)).is_ok());
        assert!(same_frames(100, 97, || Ok(98)).is_err());
    }
}
