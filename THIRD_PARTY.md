# Third-party software in Squeeze

Squeeze runs these command-line tools as separate programs ("sidecars"). They
are not linked into Squeeze; each keeps its own licence. The Windows installer
must ship every tool's licence text: `scripts/fetch-sidecars.ps1` collects the
texts it finds into `src-tauri/licenses/`, and `src-tauri/tauri.sidecars.conf.json`
bundles that folder and this file into the install folder (`licenses/`). Texts
the packages do not contain must be added by hand (column "Text from").

Exact versions, download URLs and SHA256 hashes are in
`scripts/sidecars.lock.json`. Each entry records how it was verified
(`verification`, `verified_on`, `verified_how`). As of 2026-12-17, exiftool, libjpeg-turbo, oxipng and libwebp are pinned to hashes computed from
downloads of the exact URLs (exiftool's also matches the publisher's
`checksums-13.69.txt`; no PGP/Authenticode signature was checked).
**pngquant and gifsicle are UNVERIFIED**: their hosts could not be reached from
the sandbox the lock was written in, so neither URL nor hash is confirmed; fill
them in on a networked machine before building a release. libheif and libtiff
are local builds. `scripts/verify-lock.sh` downloads every pinned entry again
and compares hashes.

| Tool(s) | Package / version (lock) | Licence | Text from |
|---|---|---|---|
| ffmpeg, ffprobe | FFmpeg 7.1.1, built by `scripts/build-ffmpeg.sh` | **GPL-3.0-or-later** (built with `--enable-gpl --enable-version3`) | `COPYING.GPLv3` from the source; GPL-3.0 text from https://www.gnu.org/licenses/gpl-3.0.txt |
| exiftool | ExifTool 13.69 (Windows 64-bit zip) | Artistic-1.0-Perl or GPL-1.0-or-later (same as Perl), incl. the bundled Perl runtime in `exiftool_files/` | `exiftool_files/LICENSE` and `Licenses_Strawberry_Perl.zip` in the zip; https://exiftool.org/#license |
| cjpeg, djpeg, jpegtran | libjpeg-turbo 3.1.0 (stand-in for mozjpeg, see below) | IJG License, BSD-3-Clause, Zlib | `LICENSE.md`, `README.ijg` in the package |
| oxipng | oxipng 9.1.5 | MIT | `LICENSE.txt` in the zip |
| pngquant | pngquant 3.x (pngquant.org Windows zip) | **GPL-3.0-or-later** (libimagequant; commercial licence also offered by the author) | `COPYRIGHT` in the zip / https://github.com/kornelski/pngquant |
| cwebp | libwebp 1.6.0 | BSD-3-Clause + Google patent grant | `COPYING` and `PATENTS` from https://chromium.googlesource.com/webm/libwebp/+/refs/tags/v1.6.0 |
| gifsicle | gifsicle 1.95 (eternallybored.org Windows build) | **GPL-2.0-only** | `COPYING` in the zip |
| heif-enc, heif-dec | libheif 1.19+ (local build, e.g. MSYS2 UCRT64) | library **LGPL-3.0-or-later**, example programs MIT; codecs: libde265 LGPL-3.0, **x265 GPL-2.0-or-later**, libaom/dav1d BSD-2-Clause | MSYS2 `/ucrt64/share/licenses/<pkg>/` of each package |
| tiffcp | libtiff 4.7+ (local build, e.g. MSYS2 UCRT64) | libtiff licence (BSD-like); deps zlib, xz, zstd, libdeflate, libwebp, libjpeg under permissive licences | MSYS2 `/ucrt64/share/licenses/<pkg>/` |
| MinGW runtime DLLs (with MSYS2 builds) | libgcc, libstdc++, libwinpthread | GPL-3.0 with GCC Runtime Library Exception; winpthreads MIT/BSD | MSYS2 licence folders |

The app itself is built with Rust crates (Tauri, rusqlite with bundled SQLite,
zip, serde, ...) and npm packages (Svelte, @tauri-apps/api, the Bricolage
Grotesque and Atkinson Hyperlegible Next fonts, OFL-1.1). Their licences can be
listed with `cargo about`/`cargo license` and `npx license-checker` before a
release; this file does not reproduce them.

## Notes that matter for distribution

- **GPL tools (ffmpeg build, pngquant, gifsicle, x265 inside libheif).** Squeeze
  only starts them as separate processes, so Squeeze's own code is not a
  derivative work, but whoever distributes the installer distributes GPL
  binaries and must (1) ship the licence texts and (2) offer the corresponding
  source code (e.g. a written offer, or links to the exact source releases and
  build scripts: FFmpeg 7.1.1 + `scripts/build-ffmpeg.sh`, pngquant, gifsicle, x265,
  libheif). Keep the source archives for every version you ship.
- **FFmpeg GPL vs LGPL.** An LGPL-only FFmpeg build has no libx264/libx265, and
  Squeeze needs them to keep H.264/HEVC videos in their codec. Hence the GPL
  build.
- **HEVC/H.265 patents (x265, HEVC hardware encoders, HEIC).** HEVC is covered
  by patent pools (Access Advance, Via LA) in some countries. The x265 and
  libheif licences do not grant patent rights. Distributing an HEVC encoder may
  need a patent licence depending on where and how the product is distributed;
  get legal advice before a commercial release. H.264 (x264) is similarly
  covered by the Via LA AVC pool. AV1 (libaom/SVT-AV1) and VP9 come with
  royalty-free patent grants.
- **libheif is LGPL.** The MSYS2 build ships libheif as a DLL next to the tools,
  so users can replace it, which satisfies the LGPL's relinking requirement.
  Ship the LGPL-3.0 and GPL-3.0 texts.
- **mozjpeg vs libjpeg-turbo.** The plan names mozjpeg (better compression at
  the same quality). mozjpeg publishes no official Windows binaries, so the
  lock ships libjpeg-turbo's `cjpeg`/`djpeg`/`jpegtran`, which accept the same
  options Squeeze uses. Its IJG licence requires this notice in the
  documentation: *"This software is based in part on the work of the
  Independent JPEG Group."* To use mozjpeg, build it (CMake + MSVC) and supply
  it through `-LocalToolDir`; mozjpeg carries the same IJG/BSD/Zlib terms.
- **ExifTool** is under the Perl licence; the Windows package includes a Perl
  runtime (`exiftool_files/`), which is installed next to `exiftool.exe`.

## What the quasar installer actually contains (2026-12-17)

- **Downloaded and SHA-256-verified against `scripts/sidecars.lock.json`:** ExifTool 13.69, libjpeg-turbo 3.1.0 (`cjpeg`, `djpeg`, `jpegtran`), oxipng 9.1.5, libwebp 1.6.0 (`cwebp`).
- **Built from source:** FFmpeg + ffprobe 7.1.1 (https://ffmpeg.org/releases/ffmpeg-7.1.1.tar.xz) with `scripts/build-ffmpeg.sh`, against the MSYS2 UCRT64 packages of x264, x265, dav1d, SVT-AV1, libaom, libvpx, libvpl, zlib and liblzma.
- **Built from MSYS2 UCRT64 packages** (signed by the MSYS2 pacman repository): libheif 1.23.7 (`heif-enc`, `heif-dec`) with its codec DLLs (x265, libde265, libaom, dav1d, ...), and libtiff 4.7.2 (`tiffcp`), copied together with every DLL `ntldd -R` lists. SHA-256 of each copied file is in `src-tauri/binaries/sidecars.manifest.json` at build time. Source for the exact versions: https://packages.msys2.org (packages `mingw-w64-ucrt-x86_64-libheif`, `-libtiff`) and the upstream projects.
- **Not bundled:** pngquant and gifsicle, because their only Windows downloads cannot be verified against a publisher checksum. Without them, lossy PNG falls back to lossless oxipng, and GIF files are left as they are (counted as "left as they were").
- Licence texts for all of the above are installed under `licenses/` next to the app. GPL components (FFmpeg build, x265) are run only as separate programs; their source is available from the links above and from the FFmpeg and x265 project sites.
