#!/usr/bin/env bash
# Equivalent synthetic fixture shapes; encoder versions can change file hashes.
set -euo pipefail
: "${VP:?set VP to a new private benchmark directory}"
mkdir -p "$VP/fixtures" "$VP/controls"
for target in "$VP/fixtures/video.mkv" "$VP/fixtures/video.webm"; do
  codec=(-c:v libx264 -preset ultrafast -tune zerolatency)
  if [[ "$target" == *.webm ]]; then codec=(-c:v libvpx-vp9 -deadline realtime -cpu-used 6); fi
  ffmpeg -nostdin -v error -n -f lavfi -i testsrc2=size=640x360:rate=30:duration=4 \
    -an -pix_fmt yuv420p "${codec[@]}" "$target"
done
for spec in 'libopus' 'libvorbis'; do
  for video in 'h264' 'vp9'; do
    ext=mkv; channels=1
    if [[ "$video" == vp9 ]]; then ext=webm; channels=2; fi
    ffmpeg -nostdin -v error -n -i "$VP/fixtures/video.$ext" -f lavfi -i sine=frequency=440:duration=4 \
      -map 0:v -map 1:a -c:v copy -c:a "$spec" -ac "$channels" "$VP/fixtures/$video-$spec.$ext"
  done
  ffmpeg -nostdin -v error -n -f lavfi -i sine=frequency=440:duration=4 -c:a "$spec" "$VP/controls/audio-$spec.ogg"
done
ffmpeg -nostdin -v error -n -i "$VP/fixtures/video.mkv" -f lavfi -i sine=frequency=440:duration=4 \
  -f lavfi -i sine=frequency=880:duration=4 -map 0:v -map 1:a -map 2:a -c:v copy -c:a libopus -ac 2 "$VP/fixtures/h264-two-opus.mkv"
printf 'bad media\n' > "$VP/controls/corrupt.mkv"
python3 - <<'PY'
import os
from pathlib import Path
root = Path(os.environ["VP"]).resolve()
uri = (root / "fixtures/video.mkv").as_uri()
(root / "controls/indirect.m3u8").write_text(f"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXTINF:4.0,\n{uri}\n#EXT-X-ENDLIST\n")
PY
ffmpeg -nostdin -v error -n -i "$VP/fixtures/video.mkv" -map 0:v -c:v copy "$VP/controls/source.mp4"
