# Bundled sidecar tools

`scripts/fetch-sidecars.ps1` (Windows) fills this folder from the pinned
versions and SHA256 hashes in `scripts/sidecars.lock.json`. Tauri's `externalBin` expects one file per tool,
named with the Rust target triple, e.g. for Windows:

```
ffmpeg-x86_64-pc-windows-msvc.exe
ffprobe-x86_64-pc-windows-msvc.exe
exiftool-x86_64-pc-windows-msvc.exe
cjpeg-x86_64-pc-windows-msvc.exe
jpegtran-x86_64-pc-windows-msvc.exe
oxipng-x86_64-pc-windows-msvc.exe
pngquant-x86_64-pc-windows-msvc.exe
cwebp-x86_64-pc-windows-msvc.exe
djpeg-x86_64-pc-windows-msvc.exe
gifsicle-x86_64-pc-windows-msvc.exe
heif-enc-x86_64-pc-windows-msvc.exe
heif-dec-x86_64-pc-windows-msvc.exe
tiffcp-x86_64-pc-windows-msvc.exe
```

The list must equal `squeeze_core::tool::ALL_TOOLS` (every tool core
runs; a test in `src-tauri/src/lib.rs` compares them). `heif-convert` is only
a fallback for old libheif builds without `heif-dec` and is not bundled.

Files the tools need beside them at run time (the DLLs of the MSYS2/VC
builds, exiftool's `exiftool_files` Perl runtime) go to `runtime/`; the
script writes `../tauri.sidecar-runtime.conf.json`, which bundles them as
resources at the install root (on Windows the resource folder is the
install folder, next to `squeeze.exe` and the tools).

The list is declared in `../tauri.sidecars.conf.json`, not in
`tauri.conf.json`: `tauri-build` refuses to build when a declared
`externalBin` file is missing, so declaring them in the main config would
break every `cargo build`/`cargo check` until the binaries exist. Bundle
with the packaging configs merged in (tauri-cli 2 merges repeated
`--config` values in order; if yours takes only one, merge the two JSON
files' `bundle` objects into one file):

```
cargo tauri build --config src-tauri/tauri.sidecars.conf.json --config src-tauri/tauri.sidecar-runtime.conf.json
```

At install time Tauri puts each tool next to `squeeze.exe` (suffix
removed). The app passes that directory to the service as
`ServiceConfig::sidecar_dir`, which sets `SQUEEZE_SIDECAR_DIR` (unless
already set), so `Tool::locate` finds the bundled tool first and falls back
to `PATH` (development). The binaries themselves are not committed (see
`../.gitignore`).
