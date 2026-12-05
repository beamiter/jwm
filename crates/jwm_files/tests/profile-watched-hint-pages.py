#!/usr/bin/env python3
"""Matched query-page costs on a single host, with raw exact file witnesses."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import runpy

PROFILES = {"dense-path": 50, "dense-ranked": 50, "sparse": 2, "miss": 0}
ARMS = ("staged", "hint")
PAIRS = 16


def sha256(data):
    return hashlib.sha256(data).hexdigest()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for item in ("manifest", "test-binary", "output"):
        parser.add_argument("--" + item, type=Path, required=True)
    args = parser.parse_args()
    manifest_raw = args.manifest.read_bytes()
    manifest = json.loads(manifest_raw)
    files = manifest["file_count"]
    if files not in (10_000, 100_000) or manifest["root"] != "search-root":
        raise ValueError("Expected the canonical Files 10k/100k corpus")
    args.output.mkdir(mode=0o700)
    (args.output / "manifest.json").write_bytes(manifest_raw)
    raw = args.output / "raw"
    raw.mkdir(mode=0o700)
    probe = runpy.run_path(str(Path(__file__).with_name("profile-search-index.py")))["run_probe"]
    env = dict(
        os.environ,
        JWM_FILE_SEARCH_PILOT_ROOT=str(args.manifest.parent / manifest["root"]),
        JWM_FILE_SEARCH_PROFILE_FILES=str(files),
    )
    command = [
        str(args.test_binary), "index_worker::tests::compare_dense_sparse_and_empty_page_costs",
        "--exact", "--ignored", "--nocapture", "--test-threads=1",
    ]
    profiles = tuple(PROFILES)
    with (args.output / "trials.jsonl").open("w", encoding="utf-8") as stream:
        for pair in range(1, PAIRS + 1):
            # Rotate workload order so fixed thermal/host drift doesn't always
            # precede the same term. Keep each pair adjacent and on one corpus.
            offset = (pair - 1) % len(profiles)
            for profile in profiles[offset:] + profiles[:offset]:
                order = ARMS if (pair + profiles.index(profile)) % 2 else ARMS[::-1]
                digests = []
                for mode in order:
                    env["JWM_HINT_QUERY_PROFILE"] = profile
                    env["JWM_HINT_COMPARISON_MODE"] = mode
                    output, code, outcome, cost = probe(command, env, 30, raw)
                    name = f"{pair:02}-{profile}-{mode}.log"
                    (raw / name).write_bytes(output)
                    matches = re.findall(rb"watch-page-ab (\{[^\n]+\})", output)
                    row = json.loads(matches[0]) if len(matches) == 1 else {}
                    row.update(pair=pair, order=order, evidence=name, sha256=sha256(output),
                               expected_mode=mode, expected_profile=profile, exit_code=code,
                               outcome=outcome, rss_kib=cost.get("process_peak_rss_kib"))
                    stream.write(json.dumps(row) + "\n")
                    stream.flush()
                    if not (
                        outcome == "passed" and code == 0 and row.get("mode") == mode
                        and row.get("profile") == profile and row.get("files") == files
                        and row.get("think_ms") == 800 and row.get("first_rows") == PROFILES[profile]
                        and row.get("cold_total_us") == row.get("build_us", -1) + row.get("first_us", -1)
                        and isinstance(row["rss_kib"], int) and row["rss_kib"] > 0
                        and (isinstance(row.get("next_us"), int) if profile.startswith("dense-")
                             else row.get("next_us") is None)
                    ):
                        raise ValueError(name + ": " + output[-3500:].decode(errors="replace"))
                    digests.append(row["digest"])
                if digests[0] != digests[1]:
                    raise ValueError(f"{pair} {profile}: failed matched identity/body witness")
    (args.output / "provenance.json").write_text(json.dumps(dict(
        files=files, pairs_per_profile=PAIRS, profiles=list(PROFILES),
        binary_sha256=sha256(args.test_binary.read_bytes()), manifest_sha256=sha256(manifest_raw),
    )) + "\n", encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
