#!/bin/sh
set -eu
: "${VP:?set VP to a private benchmark workspace}"
mkdir -p "$VP/fixtures"
cd "$VP/fixtures"
ffmpeg -v error -y -f lavfi -i testsrc2=size=320x180:rate=30 -t 4 -c:v libx264 -preset ultrafast -threads 2 -g 15 -pix_fmt yuv420p h264-short.mp4
ffmpeg -v error -y -f lavfi -i testsrc2=size=640x360:rate=30 -f lavfi -i sine=frequency=300:sample_rate=48000 -t 4 -c:v libx264 -preset veryfast -threads 2 -g 120 -c:a aac -pix_fmt yuv420p h264-long-av.mp4
ffmpeg -v error -y -f lavfi -i testsrc2=size=3840x2160:rate=24 -t 3 -c:v libx264 -preset ultrafast -threads 2 -g 72 -pix_fmt yuv420p h264-4k.mp4
ffmpeg -v error -y -f lavfi -i testsrc2=size=640x360:rate=30 -t 4 -c:v libvpx-vp9 -deadline realtime -cpu-used 6 -threads 2 -g 120 -pix_fmt yuv420p vp9.webm
sha256sum ./*
