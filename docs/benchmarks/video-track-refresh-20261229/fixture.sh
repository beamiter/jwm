#!/usr/bin/env bash
set -euo pipefail
printf '1\n00:00:00,000 --> 00:00:04,000\nCaption\n' > subtitle.srt
ffmpeg -hide_banner -loglevel error -f lavfi -i color=c=blue:s=160x90:r=10:d=4 -f lavfi -i sine=frequency=220:duration=4 -i subtitle.srt -map 0:v -map 1:a -map 1:a -map 1:a -map 1:a -map 2:s -map 2:s -map 2:s -map 2:s -c:v libvpx -c:a libopus -c:s srt -metadata:s:a:0 title='中文音轨' -metadata:s:a:0 language=chi -metadata:s:a:1 title='English commentary' -metadata:s:a:1 language=eng -metadata:s:a:2 language=fra -metadata:s:s:0 title='日本語' -metadata:s:s:0 language=jpn -metadata:s:s:1 title='English' -metadata:s:s:1 language=eng -y tracks.mkv
