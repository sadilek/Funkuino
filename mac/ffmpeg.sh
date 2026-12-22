#!/usr/bin/env bash
# Build the small, static ffmpeg that ships inside Funkuino.app.
#
#     mac/ffmpeg.sh mac/build/ffmpeg
#
# Why from source rather than a ready-made binary:
#
# * There is no official macOS build. ffmpeg.org links third-party builders, and
#   a signed app should not carry a binary nobody in this project has looked at.
# * Homebrew's build is dynamically linked against 25 libraries (57 MB) that
#   would have to be copied and relocated on every update, and it is configured
#   --enable-gpl.
# * Built here it is ~10 MB, LGPL (libmp3lame is LGPL; no GPL component is
#   enabled), and this script *is* the "corresponding source" statement.
#
# Only what this project calls is enabled. Notably there is no network support:
# yt-dlp downloads by itself and hands ffmpeg local files.
set -euo pipefail

OUT="${1:?usage: ffmpeg.sh OUT_DIR}"
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"
WORK="$(dirname "$OUT")/.ffmpeg-build"
PREFIX="$WORK/prefix"
JOBS="$(sysctl -n hw.ncpu)"
mkdir -p "$WORK"

# Pinned, so a changed tarball fails the build instead of ending up in a signed
# app. ffmpeg.org publishes a signature but no checksum; to bump the version,
# check the new tarball against the .asc next to it first.
FFMPEG=ffmpeg-7.1.1
FFMPEG_SHA256=733984395e0dbbe5c046abda2dc49a5544e7e0e1e2366bba849222ae9e3a03b1
LAME=lame-3.100
LAME_SHA256=ddfe36cab873794038ae2c1210557ad34857a4b6bdc515785d1da9e175b1da1e

# The exact surface this project uses: prepare.rs (concat demuxer, covers, the
# spoken intro's apad/aresample) and yt-dlp's post-processing (libmp3lame,
# metadata, thumbnails). Thumbnails arrive as WebP or PNG as often as JPEG.
DECODERS="mp3 mp3float aac alac flac opus vorbis pcm_s16le pcm_s16be pcm_s24le pcm_f32le pcm_u8 mjpeg png webp"
CONFIGURE=(
    --disable-everything --disable-autodetect --disable-doc
    --disable-debug --disable-network --disable-shared --enable-static
    --disable-ffplay --enable-ffmpeg --enable-ffprobe
    --enable-libmp3lame
    # The PNG decoder needs zlib, and --disable-autodetect stops configure from
    # finding the system's; without this line it drops png without a word.
    --enable-zlib
    --enable-decoder="${DECODERS// /,}"
    --enable-encoder=libmp3lame,pcm_s16le,mjpeg,png
    --enable-demuxer=mp3,mov,ogg,matroska,wav,aiff,flac,aac,image2,concat
    --enable-muxer=mp3,wav,image2,ipod
    --enable-parser=mpegaudio,aac,flac,opus,vorbis,png,mjpeg
    --enable-filter=aformat,anull,aresample,apad,atrim,aselect,asetnsamples,format,null,scale,copy
    --enable-protocol=file,pipe
    --enable-bsf=null,aac_adtstoasc,extract_extradata,mjpeg2jpeg
    --enable-swresample --enable-swscale
)

# fetch URL SHA256 -> unpacked in $WORK/src
fetch() {
    local archive="$WORK/${1##*/}"
    [[ -f "$archive" ]] || curl -fL --progress-bar -o "$archive.part" "$1"
    [[ -f "$archive" ]] || mv "$archive.part" "$archive"
    echo "$2  $archive" | shasum -a 256 -c -
    tar -xf "$archive" -C "$WORK/src"
}

rm -rf "$WORK/src"
mkdir -p "$WORK/src"
fetch "https://downloads.sourceforge.net/project/lame/lame/${LAME#lame-}/$LAME.tar.gz" "$LAME_SHA256"
fetch "https://ffmpeg.org/releases/$FFMPEG.tar.xz" "$FFMPEG_SHA256"

echo "Building libmp3lame…"
cd "$WORK/src/$LAME"
./configure --prefix="$PREFIX" --disable-shared --enable-static --disable-frontend --disable-dependency-tracking
make -j"$JOBS"
make install

echo "Building ffmpeg…"
cd "$WORK/src/$FFMPEG"
./configure --prefix="$PREFIX" --extra-cflags="-I$PREFIX/include" --extra-ldflags="-L$PREFIX/lib" "${CONFIGURE[@]}"
make -j"$JOBS"

# configure drops an enabled component whose dependency is missing and still
# succeeds. That is how the first build shipped without png, and so could not
# turn PNG thumbnails into covers.
built="$(./ffmpeg -hide_banner -decoders)"
for decoder in $DECODERS; do
    awk -v name="$decoder" '$2 == name { found = 1 } END { exit !found }' <<<"$built" ||
        { echo "configure silently dropped the decoder $decoder" >&2; exit 1; }
done

for tool in ffmpeg ffprobe; do
    cp "$tool" "$OUT/$tool"
    strip -S "$OUT/$tool"
done
du -sh "$OUT"
