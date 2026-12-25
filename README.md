# quasar

Shrink a folder of photos and videos without changing how they look. One click.

- **Install:** download `quasar_3.3.0_x64-setup.exe` from the [latest release](../../releases/latest), double-click it, done. No admin rights needed. Everything it needs is inside; it never uses the internet.
- **Use it:** click Choose to pick photos and videos or a folder (or drag them in), click the black hole. Turn on Safety copy first if you want to be able to undo; it starts off. Click again to pause (Resume or Cancel; closing the app keeps your place). The big number falls as space is saved. At the end you can slide between a photo and its original (turn off in Options). When it finishes you can undo, or delete the safety copy to get the space back.
- **Perfect quality** is the default: the pixels stay exactly the same. Options also has Invisible, Smallest and Quick. Quick skips the safety checks, so keep your own copy of the folder.

Windows 10 or 11, 64-bit. (If Windows SmartScreen warns about an unknown publisher, choose More info, then Run anyway: the installer is not code-signed.)

## For developers

See `THIRD_PARTY.md` (bundled tools and licences).

```powershell
powershell -File scripts\fetch-sidecars.ps1 -Only ffmpeg,exiftool,libjpeg-turbo,oxipng,libwebp,libheif,libtiff -LocalToolDir <folder with ffmpeg (scripts/build-ffmpeg.sh), heif-enc, heif-dec, tiffcp and their DLLs>
npx @tauri-apps/cli@2 build --config src-tauri/tauri.sidecars.conf.json --config src-tauri/tauri.sidecar-runtime.conf.json
```

## Licence

quasar's own code is under the [MIT licence](LICENSE). The bundled tools keep their own licences: see `THIRD_PARTY.md`.
