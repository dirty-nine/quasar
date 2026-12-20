#!/usr/bin/env bash
# Builds the small ffmpeg + ffprobe that quasar ships (FFmpeg 7.1.1, GPL-3.0-or-later).
# Every built-in decoder and demuxer stays; only the external libraries quasar uses are linked.
# Run in an MSYS2 UCRT64 shell. Packages:
#   pacman -S mingw-w64-ucrt-x86_64-{gcc,nasm,pkgconf,ffnvcodec-headers,amf-headers,libvpl,x264,x265,dav1d,svt-av1,aom,libvpx,zlib,xz} make diffutils
# Result: /tmp/quasar-ff/stage (ffmpeg.exe, ffprobe.exe, their DLLs, COPYING.GPLv3).
set -e
here="$(cd "$(dirname "$0")" && pwd)"
work=/tmp/quasar-ff
mkdir -p "$work/dl"
cd "$work"
src=dl/ffmpeg-7.1.1.tar.xz
[ -f $src ] || curl -sSfL -o $src https://ffmpeg.org/releases/ffmpeg-7.1.1.tar.xz
echo "733984395e0dbbe5c046abda2dc49a5544e7e0e1e2366bba849222ae9e3a03b1  $src" | sha256sum -c --quiet
rm -rf ffmpeg-7.1.1 out stage
tar -xf $src
cd ffmpeg-7.1.1
# FFmpeg 7.1.1 predates SVT-AV1 4; two calls changed.
sed -i -f "$here/ffmpeg-svtav1.sed" libavcodec/libsvtav1.c
./configure --prefix=$work/out --enable-shared --disable-static \
  --enable-gpl --enable-version3 --disable-autodetect --disable-doc --disable-debug \
  --disable-ffplay --disable-network \
  --enable-zlib --enable-lzma --enable-libx264 --enable-libx265 \
  --enable-libdav1d --enable-libsvtav1 --enable-libaom --enable-libvpx \
  --enable-ffnvcodec --enable-nvenc --enable-amf --enable-libvpl > $work/configure.log
make -j"$(( $(nproc) > 2 ? $(nproc) - 2 : 1 ))" > $work/make.log 2>&1
make install > $work/install.log 2>&1
mkdir -p $work/stage
cp $work/out/bin/*.exe $work/out/bin/*.dll COPYING.GPLv3 $work/stage/
strip $work/stage/*.exe $work/stage/*.dll   # only what we built; MSYS2 DLLs stay as packaged
# Copy every MSYS2 DLL the tools need, following dependencies.
cd $work/stage
while :; do
  more=$(for f in *.exe *.dll; do PATH="$work/stage:/ucrt64/bin:$PATH" ldd "./$f"; done | awk '$3 ~ /^\/ucrt64\//{print $3}' | sort -u)
  [ -z "$more" ] && break
  cp $more .
done
echo BUILD_OK
