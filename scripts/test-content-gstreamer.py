#!/usr/bin/env python3
"""Probe software GStreamer decoding on generated fixtures and record JSON evidence.

This probe uses fakesinks and explicit software decoders. Run with --output-dir
for persistent fixtures, pipeline logs and report.json. Exit 2 means required
runtime tooling or plugins are unavailable. Exit 1 means a case failed.
"""
import argparse
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import time
import wave


def command(argv, timeout=30):
    result = subprocess.run(argv, text=True, stdout=subprocess.PIPE,
                            stderr=subprocess.STDOUT, timeout=timeout,
                            env={**os.environ, "LC_ALL": "C"})
    return result.returncode, result.stdout


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output-dir", type=Path, required=True)
    args = parser.parse_args()
    output = args.output_dir.resolve()
    output.mkdir(parents=True, exist_ok=True)
    report = {"schema_version": 1, "scope": "software decode to fakesinks",
              "versions": {}, "cases": [], "unavailable": []}
    tools = ("gst-launch-1.0", "gst-inspect-1.0", "ffmpeg")
    for tool in tools:
        if not shutil.which(tool):
            report["unavailable"].append(tool)
        else:
            flag = "-version" if tool == "ffmpeg" else "--version"
            _, version = command([tool, flag])
            report["versions"][tool] = version.splitlines()[0]
    plugins = ("filesrc", "wavparse", "audioconvert", "audioresample", "fakesink",
               "qtdemux", "queue", "aacparse", "avdec_aac", "h264parse",
               "avdec_h264", "videoconvert")
    if shutil.which("gst-inspect-1.0"):
        for plugin in plugins:
            code, text = command(["gst-inspect-1.0", plugin])
            if code:
                report["unavailable"].append(f"plugin {plugin}: {text.strip()}")
    if report["unavailable"]:
        report["status"] = "unavailable"
    else:
        wav = output / "owned-pcm.wav"
        with wave.open(str(wav), "wb") as stream:
            stream.setnchannels(1)
            stream.setsampwidth(2)
            stream.setframerate(48000)
            stream.writeframes(b"\x00\x00" * 48000)
        mp4 = output / "owned-h264-aac.mp4"
        generate = ["ffmpeg", "-hide_banner", "-loglevel", "error", "-y",
                    "-f", "lavfi", "-i", "testsrc2=size=320x180:rate=24:duration=1",
                    "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:duration=1",
                    "-c:v", "libx264", "-threads", "1", "-pix_fmt", "yuv420p",
                    "-c:a", "aac", "-shortest", str(mp4)]
        code, text = command(generate)
        (output / "fixture-generation.log").write_text(text)
        report["fixture_generation"] = {"command": generate, "exit_code": code}
        definitions = [
            ("wav-pcm", ["filesrc", f"location={wav}", "!", "wavparse", "!",
                         "audioconvert", "!", "audioresample", "!", "fakesink",
                         "name=audio", "sync=false", "silent=false"], {"audio": "audio/x-raw"}),
        ]
        if code == 0:
            definitions.append(("mp4-h264-aac", [
                "filesrc", f"location={mp4}", "!", "qtdemux", "name=demux",
                "demux.audio_0", "!", "queue", "!", "aacparse", "!", "avdec_aac",
                "!", "audioconvert", "!", "fakesink", "name=audio", "sync=false", "silent=false",
                "demux.video_0", "!", "queue", "!", "h264parse", "!", "avdec_h264",
                "!", "videoconvert", "!", "fakesink", "name=video", "sync=false", "silent=false",
            ], {"audio": "audio/x-raw", "video": "video/x-raw"}))
        else:
            report["cases"].append({"name": "mp4-h264-aac", "status": "failed",
                                    "error": "Fixture generation failed; see fixture-generation.log"})
        for name, pipeline, expected in definitions:
            argv = ["gst-launch-1.0", "-v", *pipeline]
            started = time.monotonic()
            try:
                code, text = command(argv)
                caps = {}
                for sink, media_type in expected.items():
                    matches = re.findall(r"GstFakeSink:" + re.escape(sink)
                                         + r"\.GstPad:sink: caps = ([^\n]+)", text)
                    caps[sink] = matches[-1] if matches else None
                buffers = {sink: len(re.findall(r"GstFakeSink:" + re.escape(sink)
                                               + r": last-message = chain", text))
                           for sink in expected}
                eos = "Got EOS from element" in text
                passed = code == 0 and eos and all(buffers.values()) and all(
                    caps[sink] and caps[sink].startswith(media_type + ",")
                    for sink, media_type in expected.items())
                case = {"name": name, "command": argv, "exit_code": code,
                        "eos": eos, "sink_caps": caps, "sink_buffer_messages": buffers,
                        "status": "passed" if passed else "failed"}
            except subprocess.TimeoutExpired as error:
                text = (error.stdout or b"")
                if isinstance(text, bytes):
                    text = text.decode(errors="replace")
                case = {"name": name, "command": argv, "status": "failed", "error": "30s timeout"}
            (output / f"{name}.log").write_text(text)
            case["elapsed_seconds"] = time.monotonic() - started
            report["cases"].append(case)
        report["status"] = "passed" if all(c["status"] == "passed" for c in report["cases"]) else "failed"
    (output / "report.json").write_text(json.dumps(report, indent=2) + "\n")
    print(json.dumps(report, indent=2))
    return {"passed": 0, "failed": 1, "unavailable": 2}[report["status"]]


if __name__ == "__main__":
    sys.exit(main())
