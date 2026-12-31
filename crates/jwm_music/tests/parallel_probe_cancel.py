#!/usr/bin/env python3
"""Run the real two-child cancellation gate in a fresh owned test process."""
import argparse
import os
from pathlib import Path
import subprocess
import tempfile

SHIM = "#!/usr/bin/python3\nimport os,sys,time\nfrom pathlib import Path\nroot=Path(os.environ['JWM_MUSIC_PARALLEL_FIXTURE'])\nexpected=['-v','error','-protocol_whitelist','file','-show_entries','format=duration:format_tags=title,artist,album:stream=codec_type','-of','json','/proc/self/fd/0']\nif sys.argv[1:]!=expected:raise SystemExit('unexpected probe args')\nnames=[name for name in ['one.wav','two.wav'] if os.path.samestat((root/'music'/name).stat(),os.fstat(0))]\nif len(names)!=1:raise SystemExit('unexpected pinned file')\nmarker=root/f'ready-{names[0]}'\nwith marker.open('x') as f:f.write(str(os.getpid()))\ndeadline=time.monotonic()+2.5\nwhile time.monotonic()<deadline:time.sleep(.01)\nraise SystemExit('gate expired before cancellation')\n"

def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--features")
    options = parser.parse_args()
    manifest = Path(__file__).resolve().parents[1] / "Cargo.toml"
    with tempfile.TemporaryDirectory(prefix="jwm-music-parallel-gate-") as directory:
        root = Path(directory)
        fixture = root / "fixture"
        binary = root / "bin"
        fixture.mkdir(mode=0o700)
        binary.mkdir(mode=0o700)
        shim = binary / "ffprobe"
        shim.write_text(SHIM, encoding="utf8")
        shim.chmod(0o700)
        env = dict(os.environ, PATH=str(binary) + os.pathsep + os.environ["PATH"],
                   JWM_MUSIC_PARALLEL_FIXTURE=str(fixture))
        command = ["cargo", "test", "--locked", "--manifest-path", str(manifest), "--lib"]
        if options.features:
            command.extend(["--features", options.features])
        command.extend(["--", "--ignored", "--exact", "tests::parallel_actual_probe_cancellation_keeps_foreground_queue", "--nocapture", "--test-threads=1"])
        subprocess.run(command, env=env, check=True)
        if not all((fixture / f"ready-{name}").is_file() for name in ("one.wav", "two.wav")):
            raise RuntimeError("both real child gates must run")

if __name__ == "__main__":
    main()
