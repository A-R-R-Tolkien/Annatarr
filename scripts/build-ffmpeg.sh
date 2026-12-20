#!/bin/sh
# Minimal static FFmpeg libraries for local movie duration probing.
set -eu
cd "$(dirname "$0")/.."
mkdir -p target/native
cd target/native
test -f ffmpeg.tar.xz || curl -fLsS https://ffmpeg.org/releases/ffmpeg-8.1.4.tar.xz -o ffmpeg.tar.xz
echo '8155bdaf6640bfcec206d543a152832d1737a225eb64edf7d9e4f912f0f04bac  ffmpeg.tar.xz' | sha256sum -c -
tar -xf ffmpeg.tar.xz
cd ffmpeg-8.1.4
./configure --prefix="$PWD/../ffmpeg" --disable-autodetect --disable-everything \
  --disable-programs --disable-doc --disable-debug --disable-network --disable-x86asm \
  --disable-avdevice --disable-avfilter --disable-swresample --disable-swscale \
  --disable-encoders --disable-muxers --enable-protocol=file --enable-pic \
  --enable-demuxer=mov,matroska,avi,mpegps,mpegts,asf,flv,ogg,rm \
  --enable-parser=h264,hevc,mpegvideo,vp9,av1,aac,ac3 \
  --enable-decoder=h264,hevc,mpeg2video,vp9,mpeg4,aac,ac3
make -j"${JOBS:-4}" install
