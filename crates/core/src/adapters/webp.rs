//! WebP via `cwebp`. Animated WebP is rejected (cwebp cannot encode it).

use super::{abs, pick, quality, require_exists, run_checked, Staged};
use crate::compressor::{Compressor, TechniqueInfo};
use crate::{Error, Mode, Result, Settings, SkipReason};

/// Which technique will run for these settings, or why none can.
pub fn technique_for(mode: &Mode, s: &Settings) -> Result<&'static str> {
    match quality(mode) {
        None => pick(s, "webp.cwebp_lossless", None),
        Some(_) => pick(s, "webp.cwebp_lossy", Some("webp.cwebp_lossless")),
    }
}
use std::ffi::OsString;
use std::io::Read;
use std::path::Path;

pub struct WebpAdapter;

/// True if the RIFF/WEBP file contains an ANIM chunk (animated).
fn is_animated(path: &Path) -> Result<bool> {
    let mut buf = Vec::new();
    std::fs::File::open(path)?.take(4096).read_to_end(&mut buf)?;
    Ok(buf.windows(4).any(|w| w == b"ANIM"))
}

impl Compressor for WebpAdapter {
    fn id(&self) -> &'static str {
        "webp"
    }

    fn supports(&self, ext: &str, _mode: &Mode) -> bool {
        ext == "webp"
    }

    fn techniques(&self) -> Vec<TechniqueInfo> {
        vec![
            TechniqueInfo {
                id: "webp.cwebp_lossless",
                label: "WebP lossless re-encode",
                kinds: vec!["image"],
                why: "Re-encodes with the slowest, smallest lossless settings; pixels stay identical.",
                why_not: "Slow, and gains are small if the file was already lossless-optimised. Animated WebP is refused.",
                risk: "None: pixels are identical.",
                typical_savings: "5-20%",
                lossy: false,
            },
            TechniqueInfo {
                id: "webp.cwebp_lossy",
                label: "WebP lossy re-encode",
                kinds: vec!["image"],
                why: "Re-encodes at a lower quality for bigger savings.",
                why_not: "Generation loss if the source was already lossy WebP. Animated WebP is refused.",
                risk: "Low at default quality; artefacts at low quality.",
                typical_savings: "20-50%",
                lossy: true,
            },
        ]
    }

    fn compress(&self, input: &Path, output: &Path, s: &Settings) -> Result<()> {
        let (input, output) = (&abs(input), &abs(output));
        require_exists(input)?;
        let technique = technique_for(&s.mode, s)?;
        if is_animated(input)? {
            return Err(Error::skip(SkipReason::Unsupported, "animated WebP is not supported by cwebp"));
        }
        let staged = Staged::new(output, "webp");
        let mut a: Vec<OsString> = Vec::new();
        if technique == "webp.cwebp_lossless" {
            // -exact keeps RGB under fully transparent pixels.
            a.extend(["-lossless".into(), "-z".into(), "9".into(), "-exact".into()]);
        } else {
            let q = quality(&s.mode).unwrap_or(82);
            a.extend(["-q".into(), q.to_string().into(), "-m".into(), "6".into()]);
        }
        a.extend(["-metadata".into(), "all".into()]);
        a.extend(["-mt".into(), "-quiet".into(), input.into(), "-o".into(), staged.path().into()]);
        run_checked(&crate::tool::CWEBP, &a)?;
        staged.commit()
    }
}

/// Whether a WebP file stores its image lossily: `Some(true)` for a `VP8 `
/// image chunk (lossy), `Some(false)` for `VP8L` (lossless), `None` when it
/// is not a parsable RIFF/WEBP file. Walks the chunk headers only (a VP8X
/// file may put a large ICC profile before the image chunk). For animated
/// files the first frame decides.
pub fn is_lossy(path: &Path) -> Option<bool> {
    use std::io::{Seek, SeekFrom};
    let mut f = std::fs::File::open(path).ok()?;
    let mut head = [0u8; 12];
    f.read_exact(&mut head).ok()?;
    if &head[0..4] != b"RIFF" || &head[8..12] != b"WEBP" {
        return None;
    }
    // Bounded: a malformed file cannot make this loop for long.
    for _ in 0..64 {
        let mut ch = [0u8; 8];
        f.read_exact(&mut ch).ok()?;
        let size = u32::from_le_bytes([ch[4], ch[5], ch[6], ch[7]]) as i64;
        match &ch[0..4] {
            b"VP8 " => return Some(true),
            b"VP8L" => return Some(false),
            b"ANMF" => {
                // Frame header (16 bytes), then the frame's own chunks.
                f.seek(SeekFrom::Current(16)).ok()?;
                continue;
            }
            _ => {}
        }
        f.seek(SeekFrom::Current(size + (size & 1))).ok()?;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::is_lossy;

    fn chunk(tag: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = tag.to_vec();
        v.extend((body.len() as u32).to_le_bytes());
        v.extend(body);
        if body.len() % 2 == 1 {
            v.push(0);
        }
        v
    }

    fn riff(chunks: &[Vec<u8>]) -> Vec<u8> {
        let body: Vec<u8> = chunks.concat();
        let mut v = b"RIFF".to_vec();
        v.extend(((body.len() + 4) as u32).to_le_bytes());
        v.extend(b"WEBP");
        v.extend(body);
        v
    }

    fn check(bytes: &[u8]) -> Option<bool> {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("x.webp");
        std::fs::write(&p, bytes).unwrap();
        is_lossy(&p)
    }

    #[test]
    fn tells_lossy_from_lossless_webp() {
        assert_eq!(check(&riff(&[chunk(b"VP8 ", &[1, 2, 3])])), Some(true));
        assert_eq!(check(&riff(&[chunk(b"VP8L", &[1, 2, 3, 4])])), Some(false));
        // Extended format: VP8X, a (large, odd-sized) ICC profile, alpha, then the image.
        let ext = riff(&[
            chunk(b"VP8X", &[0; 10]),
            chunk(b"ICCP", &vec![7u8; 5001]),
            chunk(b"ALPH", &[0; 3]),
            chunk(b"VP8 ", &[0; 4]),
        ]);
        assert_eq!(check(&ext), Some(true));
        let anim = riff(&[chunk(b"VP8X", &[0; 10]), chunk(b"ANIM", &[0; 6]), {
            let mut frame = vec![0u8; 16];
            frame.extend(chunk(b"VP8L", &[0; 2]));
            chunk(b"ANMF", &frame)
        }]);
        assert_eq!(check(&anim), Some(false));
    }

    #[test]
    fn unparsable_files_are_unknown() {
        assert_eq!(check(b""), None);
        assert_eq!(check(b"RIFF\0\0\0\0WAVEfmt "), None);
        assert_eq!(check(&riff(&[chunk(b"VP8X", &[0; 10])])), None, "no image chunk");
        assert_eq!(check(b"\xff\xd8\xff\xe0 a jpeg"), None);
    }
}
