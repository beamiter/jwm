"""Summarize only complete, same-run ABBA Notes GUI timing receipts."""
import argparse
import json
import math
from pathlib import Path
import re
import statistics

KEYS = ("clear_to_first_actionable_ms", "clear_to_final_visible_ms",
        "activate_to_focused_editor_ms")
ORDER = ("baseline","candidate","candidate","baseline")
SUCCESS = "notes-empty-filter-actionable-order-and-replacement-observed"


def summarize(receipts, baseline_sha, candidate_sha):
    if not all(re.fullmatch(r"[0-9a-f]{40}", sha) for sha in (baseline_sha,candidate_sha)):
        raise ValueError("require exact source commits")
    if baseline_sha == candidate_sha or len(receipts) != len(ORDER):
        raise ValueError("require four distinct matched ABBA sessions")
    groups = {variant: [] for variant in ("baseline","candidate")}
    for expected, receipt in zip(ORDER,receipts):
        if (receipt.get("variant") != expected or receipt.get("outcome") != SUCCESS
                or receipt.get("backend") != "x11" or receipt.get("notes") != 2048
                or receipt.get("warm_index") is not True or len(receipt.get("samples",[])) != 3):
            raise ValueError("incomplete or mislabelled fixture session")
        for sample in receipt["samples"]:
            if set(sample) != set(KEYS) or any(type(sample[k]) not in (int,float)
                    or not math.isfinite(sample[k]) or sample[k] <= 0 for k in KEYS):
                raise ValueError("invalid sample")
            if sample[KEYS[0]] > sample[KEYS[1]]:
                raise ValueError("final viewport was observed before first actionable row")
            groups[expected].append(sample)
    summary = {}
    for k in KEYS:
        summary[k] = {}
        for variant, samples in groups.items():
            ordered = sorted(s[k] for s in samples)
            summary[k][variant] = {"count":len(ordered),"p50":statistics.median(ordered),
                                   "p95_nearest_rank":ordered[math.ceil(.95*len(ordered))-1]}
    return {"baseline_sha":baseline_sha,"candidate_sha":candidate_sha,
            "order":ORDER,"samples_per_variant":6,"sessions":receipts,"metrics_ms":summary,
            "scope":"warm private X11 keyboard clear to actionable semantic row and ordered visible viewport; exact editor clipboard verified after activation; not physical scanout"}


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("receipts",nargs=4,type=Path)
    p.add_argument("--baseline-sha",required=True)
    p.add_argument("--candidate-sha",required=True)
    p.add_argument("--output",type=Path,required=True)
    args = p.parse_args()
    receipts=[]
    for path in args.receipts:
        records = [json.loads(line) for line in path.read_text().splitlines() if line.startswith("{")]
        if len(records)!=1:
            raise ValueError("expected exactly one result from each session")
        receipts.extend(records)
    result=summarize(receipts,args.baseline_sha,args.candidate_sha)
    with args.output.open("x") as output:
        json.dump(result,output,indent=2)
        output.write("\n")
    print(json.dumps(result["metrics_ms"]))


if __name__=="__main__":
    main()
