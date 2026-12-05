#!/usr/bin/env python3
"""Audit the selected Folio preview from a captured, fixed-profile frame."""
import argparse
import hashlib
import json
from pathlib import Path
import re
import subprocess


def command(*args, data=None):
    return subprocess.run(args, input=data, capture_output=True, check=True, timeout=12).stdout


def audit(path, target):
    data = path.read_bytes()
    shape = command("identify", "-ping", "-format", "%w %h", "-", data=data).decode()
    if shape != "1540 940":
        raise ValueError(f"unexpected frame dimensions: {shape}")
    # Fixed 1540 x 940 X11 profile. Examine only the selected item's details,
    # not the result column, where both duplicate parents appear.
    crop = command("convert", "png:-", "-crop", "267x277+1247+81", "+repage",
                   "-resize", "300%", "-negate", "-colorspace", "Gray", "png:-", data=data)
    recognized = command("tesseract", "stdin", "stdout", "--psm", "11", "-l", "eng",
                         data=crop).decode()
    normalized = "".join(recognized.lower().split())
    markers = {"alpha": "alpha-proof-4701", "beta": "beta-proof-7193"}
    other = "beta" if target == "alpha" else "alpha"
    matched = (markers[target] in normalized
               and re.search(rf"projects/{target}/records/", normalized) is not None
               and markers[other] not in normalized
               and f"projects/{other}/records/" not in normalized)
    return {"schema": "folio-selected-preview-preflight-1", "target": target,
            "frame_sha256": hashlib.sha256(data).hexdigest(), "dimensions": shape,
            "method": "fixed-profile right-details crop and ASCII sentinels",
            "ocr": recognized, "matches_expected_selection": matched}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("frame", type=Path)
    parser.add_argument("target", choices=("alpha", "beta"))
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    result = audit(args.frame, args.target)
    with args.output.open("x", encoding="utf-8") as stream:
        json.dump(result, stream, ensure_ascii=False, indent=2)
        stream.write("\n")
    if not result["matches_expected_selection"]:
        raise SystemExit("The selected preview did not independently identify the expected result")


if __name__ == "__main__":
    main()
