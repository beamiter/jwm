#!/usr/bin/env python3
"""Cardinality-only adapter of frozen75 rules to untouched confirmation13."""

import argparse, hashlib, importlib.util, json, collections
from pathlib import Path

p = argparse.ArgumentParser()
p.add_argument("--selection", type=Path, required=True)
p.add_argument("--baseline", type=Path, required=True)
p.add_argument("--candidate", type=Path, required=True)
p.add_argument("--output", type=Path, required=True)
a = p.parse_args()
path = (
    Path(__file__).resolve().parents[1]
    / "artifacts/knowledge-qasper-frozen75-scorer.py"
)
assert (
    hashlib.sha256(path.read_bytes()).hexdigest()
    == "ffb62363673cd88bbbf1794d0203249ecd9913a8a11c695bf69c419a35b2cd34"
), "Frozen75 scorer changed; preserve protocol first"
s = importlib.util.spec_from_file_location("frozen_generation", path)
g = importlib.util.module_from_spec(s)
s.loader.exec_module(g)
g.ARMS = {"R3", "SR"}
selection = json.load(open(a.selection))
gold = {
    q["id"]: {
        "paper": p["id"],
        "question": q["question"],
        "answers": [x["answer"] for x in q["annotations"]],
    }
    for p in selection["papers"]
    for q in p["questions"]
}
assert len(gold) == 13
b = json.load(open(a.baseline))
c = json.load(open(a.candidate))
raw = [
    dict(
        r,
        raw_arm=r["arm"],
        arm="SR" if r["arm"].upper() == "SR3" else r["arm"],
        raw_status=r["status"],
        status="model_error" if r["status"] == "invalid_answer" else r["status"],
    )
    for r in b["rows"] + c["rows"]
]
keys = [(r["id"], r["arm"].upper()) for r in raw]
assert len(keys) == len(set(keys)) == 26
assert set(keys) == {(id, arm) for id in gold for arm in g.ARMS}
rows = [g.score(r, gold[r["id"]]) for r in raw]
by = {(r["id"], r["arm"]): r for r in rows}
transitions = []
for id in gold:
    x = by[id, "R3"]
    y = by[id, "SR"]
    if x["extractive_eligible"]:
        transitions.append(
            {
                "id": id,
                "paper": gold[id]["paper"],
                "baseline": x["verified_reference_complete"],
                "candidate": y["verified_reference_complete"],
                "transition": "improved"
                if y["verified_reference_complete"]
                and not x["verified_reference_complete"]
                else "regressed"
                if x["verified_reference_complete"]
                and not y["verified_reference_complete"]
                else "unchanged",
            }
        )
result = {
    "status_projection": "Same frozen75 adapter: native InvalidAnswer preserved as raw_status and mapped to model_error, never a success/abstention.",
    "scope": "Untouched4-paper13-question fresh sample, outsideallprior28papers. Cardinality/arm adapter ONLY of frozen75 scorerSHAffb6236. No normalization, acceptance threshold, references or scoring rule changed. Citation integrity/reference coverage remain distinct from semantic answer correctness.",
    "selection_sha256": hashlib.sha256(a.selection.read_bytes()).hexdigest(),
    "frozen_scorer_sha256": hashlib.sha256(path.read_bytes()).hexdigest(),
    "inputs_sha256": {
        "baseline": hashlib.sha256(a.baseline.read_bytes()).hexdigest(),
        "candidate": hashlib.sha256(a.candidate.read_bytes()).hexdigest(),
    },
    "summary": g.summarize(rows),
    "paired_transitions": {
        "counts": dict(collections.Counter(r["transition"] for r in transitions)),
        "rows": transitions,
    },
    "rows": rows,
    "limitations": [
        "Same frozen numeric/sign/decimal/unit boundary rule retained, including separately reported edge-case limitations from independent protocol review.",
        "No consensus-unanswerable case in this4-paper sample, so no populationfalse-support/abstention-rate inference.",
        "No single overall semantic accuracy is computed. Manual relation/completeness review is separate.",
    ],
}
a.output.write_text(json.dumps(result, ensure_ascii=False, indent=2) + "\n")
print(json.dumps(result["summary"], indent=2))
print(result["paired_transitions"]["counts"])
