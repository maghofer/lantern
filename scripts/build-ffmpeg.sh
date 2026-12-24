#!/usr/bin/env bash
# Build the FFmpeg that Lantern ships: LGPL 2.1, 64-bit Windows DLLs, cross-compiled on Linux.
#
#   scripts/build-ffmpeg.sh <out-dir>
#
# Runs on GitHub (.github/workflows/ffmpeg.yml, Ubuntu 24.04) and puts two files in <out-dir>:
#   ffmpeg-<version>-win64.zip       DLLs, ffmpeg.exe (for the tests), headers, .def files, licences
#   ffmpeg-<version>-source.tar.gz   the exact sources of those DLLs, with this script
# Both go into one GitHub release; scripts/get-ffmpeg.ps1 downloads the first from there.
#
# Why not a ready-made build: those link some 50 more libraries into the DLLs, whose sources and
# notices would all have to be offered with Lantern's installer. FFmpeg's own decoders cover what
# Lantern opens; only AV1 needs a library (dav1d).
#
# To change the version: edit the versions and checksums here, VERSION in get-ffmpeg.ps1 and the
# paths in .cargo/config.toml, then push a tag "ffmpeg-<version>".
set -euo pipefail

FFMPEG=8.1.4
BUILD=1          # raise it for another build of the same FFmpeg
DAV1D=1.5.5
ZLIB=1.4
VERSION="$FFMPEG-$BUILD"

SOURCES=(
  "https://ffmpeg.org/releases/ffmpeg-$FFMPEG.tar.xz 8155bdaf6640bfcec206d543a152832d1737a225eb64edf7d9e4f912f0f04bac"
  "https://downloads.videolan.org/pub/videolan/dav1d/$DAV1D/dav1d-$DAV1D.tar.xz ca96b1d0ba3f01f55de7231d775892b64994ba061aaeeaaa4f662a390b3abf9e"
  "https://zlib.net/zlib-$ZLIB.tar.xz 4f11c512053d7bab8d9e9b89bde3575add3e4c50a383b42ef6cb837035fc5a7c"
)

out=$(mkdir -p "$1" && cd "$1" && pwd)
self=$(cd "$(dirname "$0")" && pwd)/$(basename "$0")
work=$(mktemp -d)
prefix=$work/deps
host=x86_64-w64-mingw32
jobs=$(nproc)

src=$work/ffmpeg-$VERSION-source
mkdir -p "$src" "$prefix"/{lib/pkgconfig,include}
for s in "${SOURCES[@]}"; do
  read -r url sum <<<"$s"
  file=$src/$(basename "$url")
  curl -fsSL --retry 5 --retry-all-errors -o "$file" "$url"
  echo "$sum  $file" | sha256sum -c -
  tar -xf "$file" -C "$work"
done

echo "== zlib"
make -C "$work/zlib-$ZLIB" -f win32/Makefile.gcc PREFIX=$host- -j"$jobs" libz.a
cp "$work/zlib-$ZLIB/libz.a" "$prefix/lib/"
cp "$work/zlib-$ZLIB"/{zlib.h,zconf.h} "$prefix/include/"
cat > "$prefix/lib/pkgconfig/zlib.pc" <<PC
prefix=$prefix
Name: zlib
Description: zlib
Version: $ZLIB
Libs: -L$prefix/lib -lz
Cflags: -I$prefix/include
PC

echo "== dav1d"
meson setup "$work/dav1d-build" "$work/dav1d-$DAV1D" \
  --cross-file "$work/dav1d-$DAV1D/package/crossfiles/$host.meson" \
  --prefix "$prefix" --libdir lib --buildtype release --default-library static \
  -Denable_tools=false -Denable_tests=false
ninja -C "$work/dav1d-build" install

echo "== FFmpeg"
stage=$work/ffmpeg-$VERSION
configure=(
  --arch=x86_64 --target-os=mingw32 --enable-cross-compile --cross-prefix=$host-
  --pkg-config=pkg-config --pkg-config-flags=--static
  --enable-shared --disable-static --disable-doc --disable-debug
  --disable-autodetect --disable-network
  --disable-ffplay --disable-ffprobe
  --disable-devices --enable-indev=lavfi
  --disable-pthreads --enable-w32threads
  --enable-zlib --enable-libdav1d --enable-d3d11va
  --extra-version="lantern$BUILD"
  --extra-ldflags=-static-libgcc
)
mkdir "$work/build"
cd "$work/build"
PKG_CONFIG_LIBDIR=$prefix/lib/pkgconfig "../ffmpeg-$FFMPEG/configure" --prefix="$stage" "${configure[@]}" \
  || { tail -50 ffbuild/config.log; exit 1; }

# What Lantern relies on, and what must not be in here.
for want in LIBDAV1D ZLIB H264_D3D11VA2_HWACCEL HEVC_D3D11VA2_HWACCEL AV1_D3D11VA2_HWACCEL VP9_D3D11VA2_HWACCEL; do
  grep -q "^#define CONFIG_$want 1" config.h config_components.h || { echo "missing: $want"; exit 1; }
done
for never in GPL GPLV3 LGPLV3 NONFREE VERSION3; do
  if grep -q "^#define CONFIG_$never 1" config.h; then echo "not allowed: $never"; exit 1; fi
done
make -j"$jobs"
make install

# Only Windows' own DLLs and each other: nothing from the compiler may be needed at run time.
if $host-objdump -p "$stage"/bin/*.dll | grep -i 'DLL Name' | grep -iE 'libgcc|winpthread|libstdc|zlib|dav1d'; then
  echo "a DLL needs a library that is not shipped"; exit 1
fi

echo "== licences and sources"
lic=$stage/licenses
mkdir "$lic"
{
  echo "FFmpeg $FFMPEG (https://ffmpeg.org) is licensed under the GNU Lesser General Public License,"
  echo "version 2.1 or later. Its text follows."
  echo
  echo "Lantern uses FFmpeg as separate DLLs, which you may replace with your own build. The complete"
  echo "source of these DLLs, with the script that built them, is in the file"
  echo "ffmpeg-$VERSION-source.tar.gz, offered next to every Lantern installer:"
  echo "https://github.com/maghofer/lantern/releases"
  echo
  echo "FFmpeg itself was not changed. It was configured with:"
  printf '  %s\n' "${configure[@]}"
  echo
  echo "The DLLs also contain dav1d $DAV1D and zlib $ZLIB (see dav1d-LICENSE.txt, zlib-LICENSE.txt)."
  echo
  echo "------------------------------------------------------------------------------"
  echo
  cat "$work/ffmpeg-$FFMPEG/COPYING.LGPLv2.1"
} > "$lic/FFmpeg-LICENSE.txt"
cp "$work/dav1d-$DAV1D/COPYING" "$lic/dav1d-LICENSE.txt"
cp "$work/zlib-$ZLIB/LICENSE" "$lic/zlib-LICENSE.txt"
# The C runtime start-up code that MinGW-w64 links into every DLL.
cp /usr/share/doc/mingw-w64-x86-64-dev/copyright "$lic/mingw-w64-LICENSE.txt"

cp "$self" "$src/"
{
  echo "Sources of the FFmpeg DLLs in Lantern (ffmpeg-$VERSION)"
  echo
  echo "Build them on Ubuntu 24.04 with build-ffmpeg.sh <out-dir>, after:"
  echo "  apt-get install gcc-mingw-w64-x86-64 g++-mingw-w64-x86-64 nasm meson ninja-build pkg-config zip"
  echo
  echo "Compiler used: $($host-gcc --version | head -1)"
} > "$src/README.txt"
tar -C "$work" -czf "$out/ffmpeg-$VERSION-source.tar.gz" "ffmpeg-$VERSION-source"
(cd "$work" && zip -qr9 "$out/ffmpeg-$VERSION-win64.zip" "ffmpeg-$VERSION")
cd "$out"
sha256sum ffmpeg-"$VERSION"-*
ls -la "$stage"/bin "$stage"/lib
