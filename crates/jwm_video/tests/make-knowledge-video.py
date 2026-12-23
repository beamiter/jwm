"""Build the four-second seekable Video/Notes acceptance input."""
import argparse
import json
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory


def video_source(witness):
    base = "color=c=black:size=320x180:rate=25:duration=4"
    if witness is None:
        return base
    for color, x, y in (("red", 32, 24), ("lime", 264, 48), ("blue", 56, 112)):
        base += f",drawbox=x={x-12}:y={y-12}:w=24:h=24:c={color}:t=fill"
    for bit in range(9):
        x = 99 + 14 * bit
        base += f",drawbox=x={x}:y=68:w=12:h=12:c=cyan:t=fill"
        if bit < 7:
            enable = f"mod(floor(n/{1 << bit}),2)"
        elif bit == 7:
            enable = str(witness)
        else:
            terms = "+".join(f"mod(floor(n/{1 << i}),2)" for i in range(7))
            enable = f"mod({terms}+{witness},2)"
        base += f",drawbox=x={x}:y=68:w=12:h=12:c=magenta:t=fill:enable='{enable}'"
    return base


def build(destination, witness=None):
    with TemporaryDirectory(prefix="jwm-multitrack-") as scratch:
        folder = Path(scratch)
        subs = [folder / "default.srt", folder / "selected.srt"]
        for path, marker in zip(subs, ("DEFAULT TRACK DECOY", "SAVED TRACK TWO")):
            path.write_text(f"1\n00:00:01,000 --> 00:00:02,250\n{marker}\n\n")
        subprocess.run([
            "ffmpeg", "-nostdin", "-v", "error", "-y",
            "-f", "lavfi", "-i", video_source(witness),
            "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:duration=4",
            "-f", "lavfi", "-i", "sine=frequency=880:sample_rate=48000:duration=4",
            "-i", str(subs[0]), "-i", str(subs[1]),
            "-map", "0:v", "-map", "1:a", "-map", "2:a", "-map", "3:s", "-map", "4:s",
            "-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p",
            "-c:a", "pcm_s16le", "-c:s", "srt",
            "-disposition:a:0", "default", "-disposition:a:1", "0",
            "-disposition:s:0", "default", "-disposition:s:1", "0",
            "-metadata:s:a:0", "title=Tone 440", "-metadata:s:a:1", "title=Tone 880",
            "-metadata:s:s:0", "title=Default decoy", "-metadata:s:s:1", "title=Saved evidence",
            str(destination),
        ], check=True)


def verify(path):
    probe = json.loads(subprocess.check_output([
        "ffprobe", "-v", "error", "-show_streams", "-show_format", "-of", "json", str(path)
    ]))
    streams = probe["streams"]
    assert [s["codec_type"] for s in streams] == ["video", "audio", "audio", "subtitle", "subtitle"]
    assert [s["disposition"]["default"] for s in streams[1:]] == [1, 0, 1, 0]
    assert probe["format"]["duration"] == "4.000000"
    for index, marker in enumerate((b"DEFAULT TRACK DECOY", b"SAVED TRACK TWO")):
        decoded = subprocess.check_output([
            "ffmpeg", "-nostdin", "-v", "error", "-i", str(path), "-map", f"0:s:{index}", "-f", "srt", "-"
        ])
        assert decoded.splitlines() == [b"1", b"00:00:01,000 --> 00:00:02,250", marker, b""]
    # Measure different tones by zero crossings, not simply stream metadata.
    from array import array
    import sys
    for index, expected in enumerate((440, 880)):
        payload = subprocess.check_output([
            "ffmpeg", "-nostdin", "-v", "error", "-i", str(path),
            "-map", f"0:a:{index}", "-t", "1", "-f", "s16le", "-"
        ])
        samples = array("h", payload)
        if sys.byteorder != "little":
            samples.byteswap()
        assert len(samples) == 48_000
        crossings = sum(last <= 0 < current for last, current in zip(samples, samples[1:]))
        assert abs(crossings - expected) <= 1, (crossings, expected)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("out", type=Path)
    parser.add_argument("--frame-witness", type=int, choices=(0, 1))
    args = parser.parse_args()
    build(args.out, args.frame_witness)
    verify(args.out)
    print("PASS 4 s; video, 440/880 Hz audio, decoy/evidence subtitles; non-default tracks distinguishable")
