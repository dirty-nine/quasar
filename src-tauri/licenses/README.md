# Licence texts shipped with the installer

`scripts/fetch-sidecars.ps1` copies the licence files it finds in each
sidecar package into `licenses/<package>/`. Packages without licence files
in their archive (libwebp, exiftool, the MSYS2 builds of libheif/libtiff)
need their texts added here by hand; `THIRD_PARTY.md` (repository root)
lists every tool, its licence and where the text comes from.

`tauri.sidecars.conf.json` bundles this folder and `THIRD_PARTY.md` as
resources, so the NSIS installer installs them under `licenses/` in the
install folder. Do not release an installer whose `licenses/` folder lacks a
text for any bundled tool (GPL and LGPL require the licence text to travel
with the binaries).
