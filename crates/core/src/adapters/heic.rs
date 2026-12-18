//! HEIC/HEIF: decode with libheif, re-encode with `heif-enc` at a quality.
//! There is no lossless technique, so `Mode::Lossless` is not supported.

use crate::metadata::copy_metadata_with;
use super::{abs, pick, quality, require_exists, run_checked, Staged};
use crate::compressor::{Compressor, TechniqueInfo};
use crate::tool::Tool;
use crate::{Error, Mode, Result, Settings, SkipReason};
use std::ffi::OsString;
use std::path::Path;

pub struct HeicAdapter;

/// libheif applies the container rotation to the decoded pixels, so the
/// copied EXIF orientation must be reset to avoid rotating twice.
const METADATA_EXTRA: &[&str] = &["-Orientation#=1"];

/// libheif's decoder is `heif-dec` (1.18+) or `heif-convert` (older).
pub(crate) fn decoder() -> Tool {
    let new = crate::tool::HEIF_DEC;
    if new.locate().is_ok() {
        new
    } else {
        crate::tool::HEIF_CONVERT
    }
}

impl Compressor for HeicAdapter {
    fn id(&self) -> &'static str {
        "heic"
    }

    fn supports(&self, ext: &str, mode: &Mode) -> bool {
        matches!(ext, "heic" | "heif") && !matches!(mode, Mode::Lossless)
    }

    fn techniques(&self) -> Vec<TechniqueInfo> {
        vec![TechniqueInfo {
            id: "heic.heif_enc",
            label: "HEIC re-encode (libheif)",
            kinds: vec!["image"],
            why: "Re-encodes the image at a chosen quality; the file stays HEIC.",
            why_not: "Generation loss. Photos with an HDR gain map or depth map (most iPhone photos) are skipped, because re-encoding would drop them, unless you allow it under More options.",
            risk: "Low by default (photos with HDR or depth data are left alone); medium if you allow dropping that data.",
            typical_savings: "20-50%",
            lossy: true,
        }]
    }

    fn metadata_extra_args(&self) -> &'static [&'static str] {
        METADATA_EXTRA
    }

    fn compress(&self, input: &Path, output: &Path, s: &Settings) -> Result<()> {
        let (input, output) = (&abs(input), &abs(output));
        require_exists(input)?;
        pick(s, "heic.heif_enc", None)?;
        let q = quality(&s.mode).ok_or_else(|| {
            Error::skip(SkipReason::Unsupported, "HEIC has no lossless technique; pick a lossy mode")
        })?;
        if !s.heic_drop_auxiliary {
            refuse_if_auxiliary(input)?;
        }
        // heif-dec/heif-enc get ANSI argv on Windows: plain paths only.
        crate::tool_paths::with_tool_paths(input, output, |input, output| encode(input, output, q))
    }
}

fn encode(input: &Path, output: &Path, q: u8) -> Result<()> {
    let staged = Staged::new(output, "heic");
    let work = WorkDir::new(output)?;
    let work = work.path();
    let decoded = work.join("decoded.png");
    run_checked(&decoder(), &[input.into(), decoded.clone().into()])?;
    // heif-convert writes `decoded-N.png` when the file has several images.
    let png = if decoded.is_file() {
        decoded
    } else {
        std::fs::read_dir(work)?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x == "png"))
            .min()
            .ok_or_else(|| Error::Tool("HEIC decode produced no image".to_string()))?
    };
    let a: Vec<OsString> = vec![
        "-q".into(),
        q.to_string().into(),
        png.into(),
        "-o".into(),
        staged.path().into(),
    ];
    run_checked(&crate::tool::HEIF_ENC, &a)?;
    // libheif already applied rotation (irot) to the decoded pixels, so
    // reset the copied orientation to avoid rotating twice.
    copy_metadata_with(input, staged.path(), false, METADATA_EXTRA)?;
    staged.commit()
}

/// Skips a HEIC whose HDR gain map, depth map or other auxiliary image the
/// re-encode would drop, and one whose structure cannot be read (unknown is
/// treated as "might have them": the loss would be permanent).
fn refuse_if_auxiliary(input: &Path) -> Result<()> {
    match super::heif_aux::droppable_auxiliary(input) {
        Ok(found) if found.is_empty() => Ok(()),
        Ok(found) => Err(Error::skip(
            SkipReason::HasAuxiliaryImages,
            format!("has {} that re-encoding would drop", found.join(" and ")),
        )),
        Err(e) if e.0 == super::heif_aux::CANCELLED => Err(Error::Cancelled),
        Err(e) => Err(Error::skip(
            SkipReason::HasAuxiliaryImages,
            format!("could not check it for HDR or depth data ({}), so it is left alone", e.0),
        )),
    }
}

/// Scratch directory next to the output, removed on drop (and by the
/// scheduler's orphan sweep after a crash).
struct WorkDir(std::path::PathBuf);

impl WorkDir {
    fn new(output: &Path) -> Result<WorkDir> {
        let name = output.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // `.<name>.squeeze-work-<pid>-<n>`: swept after a crash (scheduler).
        let dir = output.with_file_name(format!(".{name}.squeeze-work-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        Ok(WorkDir(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::heif_aux::tests::{bx, heif};

    fn aux_file(dir: &Path) -> std::path::PathBuf {
        let mut c = vec![0u8, 0, 0, 0];
        c.extend(b"urn:com:apple:photo:2020:aux:hdrgainmap\0");
        let mut aux = ((c.len() + 8) as u32).to_be_bytes().to_vec();
        aux.extend(b"auxC");
        aux.extend(c);
        let p = dir.join("IMG_0001.HEIC");
        std::fs::write(&p, heif(&[], &[aux, bx(b"ispe", &[0; 12])])).unwrap();
        p
    }

    #[test]
    fn heic_with_a_gain_map_is_skipped_by_default() {
        let d = tempfile::tempdir().unwrap();
        let p = aux_file(d.path());
        let out = d.path().join("out.heic");
        let r = HeicAdapter.compress(&p, &out, &Settings::default());
        match r {
            Err(Error::Skip(SkipReason::HasAuxiliaryImages, m)) => assert!(m.contains("HDR gain map"), "{m}"),
            other => panic!("expected the aux skip, got {other:?}"),
        }
        assert!(!out.exists());
    }

    #[test]
    fn unreadable_heic_structure_is_skipped_too() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("x.heic");
        std::fs::write(&p, b"\0\0\0\x10ftypheic\0\0\0\0").unwrap();
        match HeicAdapter.compress(&p, &d.path().join("o.heic"), &Settings::default()) {
            Err(Error::Skip(SkipReason::HasAuxiliaryImages, m)) => assert!(m.contains("could not check"), "{m}"),
            other => panic!("expected the aux skip, got {other:?}"),
        }
    }

    #[test]
    fn the_option_lets_the_reencode_go_ahead() {
        // With the option on, the check is not made: the (fake) file then
        // reaches the decoder, which fails on it, i.e. not the aux skip.
        let d = tempfile::tempdir().unwrap();
        let p = aux_file(d.path());
        let s = Settings { heic_drop_auxiliary: true, ..Settings::default() };
        let r = HeicAdapter.compress(&p, &d.path().join("o.heic"), &s);
        assert!(!matches!(r, Err(Error::Skip(SkipReason::HasAuxiliaryImages, _))), "{r:?}");
    }
}
