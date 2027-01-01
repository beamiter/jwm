"""Verify the private native deep-matching-note receipt, not a timing claim."""
import argparse
import hashlib
import json
import math
from pathlib import Path

from probe import TARGET, BROAD_FILTER_TERM, LONG_PATH_COUNT, LONG_PATH_TOUCH
from summarize_empty_filter import BROAD_SUCCESS, BROAD_KEYS


def expected_hashes():
    # Independently reproduce the original source and all four edits.
    payload = (TARGET + "\nunique open target\n" + BROAD_FILTER_TERM + "\n"
               + "Long notebook paragraph, punctuation, 中文 and repeated words.\n" * 1024).encode("utf8")
    hashes = []
    for cycle in range(4):
        payload += f"\nDeep target revision {cycle}\n".encode()
        if cycle:
            hashes.append(hashlib.sha256(payload).hexdigest())
    return hashes


def verify(receipt):
    if (receipt.get("outcome") != BROAD_SUCCESS or receipt.get("variant") != "candidate"
            or receipt.get("backend") != "x11" or receipt.get("notes") != LONG_PATH_COUNT
            or receipt.get("gtk_positive_control") != "action-observed"
            or receipt.get("screen_reader_enabled") is not True
            or receipt.get("long_paths") != "deep"
            or receipt.get("long_path_metadata_touched") != LONG_PATH_TOUCH-1
            or receipt.get("deep_matching_source_versions") != 4
            or receipt.get("deep_stale_replacement_rejected") is not True):
        raise ValueError("missing deep matching note or stale-row evidence")
    hashes = [sample.get("opened_source_sha256") for sample in receipt.get("samples", [])]
    if hashes != expected_hashes():
        raise ValueError("wrong revision or missing exact opened source")
    if receipt.get("warm_index") is not True or receipt.get("expected_matches") != 2047 or receipt.get("prefix_decoy_excluded") is not True:
        raise ValueError("missing exact query evidence")
    for sample in receipt["samples"]:
        if (sample.get("observed") != LONG_PATH_COUNT or sample.get("reused") != LONG_PATH_COUNT-LONG_PATH_TOUCH
                or sample.get("read_files") != LONG_PATH_TOUCH or sample.get("verified_matches") != 2047):
            raise ValueError("wrong full-index count or reads")
        for key in (*BROAD_KEYS, "worker_ms"):
            value = sample.get(key)
            if type(value) not in (float, int) or not math.isfinite(value) or value <= 0:
                raise ValueError("invalid timing witness")
        if (sample[BROAD_KEYS[0]] > sample[BROAD_KEYS[1]] or
                sample["worker_ms"] > sample[BROAD_KEYS[1]]):
            raise ValueError("invalid interval ordering")
    return {"deep_matching_source_versions":4, "deep_stale_replacement_rejected":True,
            "opened_source_sha256":hashes, "notes":LONG_PATH_COUNT,
            "scope":"private X11 exact deep matching note bytes and stale row refusal"}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("receipt", type=Path)
    args = parser.parse_args()
    records = [json.loads(line) for line in args.receipt.read_text().splitlines()
               if line.startswith("{")]
    if len(records) != 1:
        raise ValueError("expected one native receipt")
    print(json.dumps(verify(records[0])))


if __name__ == "__main__":
    main()
