"""Summarize the independent real-X11 long-path warm/sparse ABBA sessions."""
import argparse
import json
import math
from pathlib import Path
import statistics

from probe import LONG_PATH_COUNT, LONG_PATH_TOUCH
from summarize_empty_filter import BROAD_KEYS, BROAD_SUCCESS, ORDER, summarize


def summarize_mode(receipts, baseline_sha, candidate_sha, mode):
    if mode not in ("warm", "sparse") or len(receipts) != len(ORDER):
        raise ValueError("invalid long-path experiment")
    touched = LONG_PATH_TOUCH if mode == "sparse" else 0
    normalized = []
    times = {variant: [] for variant in set(ORDER)}
    for receipt, variant in zip(receipts, ORDER):
        if (receipt.get("long_paths") != mode or receipt.get("notes") != LONG_PATH_COUNT
                or receipt.get("long_path_metadata_touched") != touched
                or receipt.get("variant") != variant or receipt.get("outcome") != BROAD_SUCCESS):
            raise ValueError("missing long-path fixture evidence")
        samples = []
        for sample in receipt.get("samples", []):
            if (sample.get("observed") != LONG_PATH_COUNT or sample.get("reused") != LONG_PATH_COUNT-touched
                    or sample.get("read_files") != touched):
                raise ValueError("wrong warm-index witness")
            worker = sample.get("worker_ms")
            if (type(worker) not in (int, float) or not math.isfinite(worker) or
                    not 0 < worker <= sample.get("broad_to_final_visible_ms", 0)):
                raise ValueError("invalid worker interval")
            times[variant].append(worker)
            samples.append({key: value for key, value in sample.items()
                            if key not in {"observed","reused","read_files","worker_ms"}})
        normalized.append(dict(receipt, notes=2048, samples=samples))
    # Reuse, not weaken, the existing native order/action/source gates.
    result = summarize(normalized, baseline_sha, candidate_sha, broad=True)
    result["sessions"] = receipts
    result["long_paths"] = mode
    result["notes"] = LONG_PATH_COUNT
    result["metrics_ms"]["worker_ms"] = {
        variant: {"count":len(items), "p50":statistics.median(items),
                  "p95_nearest_rank":sorted(items)[math.ceil(.95*len(items))-1]}
        for variant, items in times.items()}
    result["scope"] = ("private X11 single full-query paste, 20,000 generated notes including "
                       "17,952 nested paths, exact actionable ordered rows and source clipboard; "
                       "sparse means eight metadata-only updates; not physical scanout")
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("receipts", nargs=4, type=Path)
    parser.add_argument("--baseline-sha", required=True)
    parser.add_argument("--candidate-sha", required=True)
    parser.add_argument("--mode", choices=("warm","sparse"), required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    receipts = []
    for path in args.receipts:
        rows = [json.loads(line) for line in path.read_text().splitlines() if line.startswith("{")]
        if len(rows) != 1:
            raise ValueError("expected exactly one receipt")
        receipts.extend(rows)
    result = summarize_mode(receipts, args.baseline_sha, args.candidate_sha, args.mode)
    with args.output.open("x") as stream:
        json.dump(result, stream, indent=2)
        stream.write("\n")
    print(json.dumps(result["metrics_ms"]))


if __name__ == "__main__":
    main()
