# quasar

Shrink a folder of photos and videos without changing how they look. One click.

- **Install:** download `quasar_1.2.0_x64-setup.exe` from the [latest release](../../releases/latest), double-click it, done. No admin rights needed. Everything it needs is inside; it never uses the internet.
- **Use it:** pick a folder (it starts on Pictures, or drag one in), click the black hole. quasar saves your originals in a safety copy first, then compresses. Click again to pause (Resume or Cancel; closing the app keeps your place). The big number falls as space is saved. At the end you can slide between a photo and its original (turn off in Options). When it finishes you can undo, or delete the safety copy to get the space back.
- **Perfect quality** is the default: the pixels stay exactly the same. Options has Invisible and Smallest if you want bigger savings.

Windows 10 or 11, 64-bit. (If Windows SmartScreen warns about an unknown publisher, choose More info, then Run anyway: the installer is not code-signed.)

## For developers

See `THIRD_PARTY.md` (bundled tools and licences).

```powershell
powershell -File scripts\fetch-sidecars.ps1 -Only ffmpeg,exiftool,libjpeg-turbo,oxipng,libwebp,libheif,libtiff -LocalToolDir <folder with heif-enc, heif-dec, tiffcp and their DLLs>
npx @tauri-apps/cli@2 build --config src-tauri/tauri.sidecars.conf.json --config src-tauri/tauri.sidecar-runtime.conf.json
```
