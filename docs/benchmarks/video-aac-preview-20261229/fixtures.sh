#!/bin/sh
set -eu
: "${VP:?set VP to a private benchmark workspace}"
mkdir -p "$VP/fixtures" "$VP/more-fixtures" "$VP/controls"
cd "$VP"
ffmpeg -v error -y -f lavfi -i testsrc2=size=320x180:rate=30 -t 4 -c:v libx264 -preset ultrafast -threads 2 -g 15 -pix_fmt yuv420p fixtures/h264-short.mp4
ffmpeg -v error -y -f lavfi -i testsrc2=size=640x360:rate=30 -f lavfi -i sine=frequency=300:sample_rate=48000 -t 4 -c:v libx264 -preset veryfast -threads 2 -g 120 -c:a aac -pix_fmt yuv420p fixtures/h264-long-av.mp4
ffmpeg -v error -y -f lavfi -i testsrc2=size=3840x2160:rate=24 -t 3 -c:v libx264 -preset ultrafast -threads 2 -g 72 -pix_fmt yuv420p fixtures/h264-4k.mp4
ffmpeg -v error -y -f lavfi -i testsrc2=size=640x360:rate=30 -t 4 -c:v libvpx-vp9 -deadline realtime -cpu-used 6 -threads 2 -g 120 -pix_fmt yuv420p fixtures/vp9.webm
ffmpeg -v error -y -f lavfi -i testsrc2=size=3840x2160:rate=24 -t 3 -c:v libx264 -preset ultrafast -threads 2 -g 12 -sc_threshold 0 -pix_fmt yuv420p more-fixtures/h264-4k-short.mp4
ffmpeg -v error -y -i fixtures/h264-long-av.mp4 -map 0:v -c:v copy -an more-fixtures/h264-long-no-audio.mp4
ffmpeg -v error -y -i fixtures/h264-long-av.mp4 -f lavfi -i sine=frequency=700:sample_rate=48000 -map 0:v -map 0:a -map 1:a -t 4 -c:v copy -c:a aac more-fixtures/h264-long-two-audio.mp4
ffmpeg -v error -y -i fixtures/h264-long-av.mp4 -c copy controls/av.mkv
ffmpeg -v error -y -i fixtures/h264-long-av.mp4 -vn -c:a copy controls/audio-only.m4a
printf 'not video\n' >controls/corrupt.mp4
printf '#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXTINF:4.0,\nfile://%s\n#EXT-X-ENDLIST\n' "$VP/fixtures/h264-short.mp4" >controls/indirect.m3u8
sha256sum fixtures/* more-fixtures/* controls/av.mkv controls/audio-only.m4a controls/corrupt.mp4
