#!/usr/bin/env python3
"""Independent exact-reference and immutable-prefix audit of frozen PDF preparations."""

import argparse
import collections
import hashlib
import json
import random
import statistics
from pathlib import Path


def normalized(text):
    return " ".join(text.casefold().split())


def reference_score(question, texts):
    refs = [
        a["answer"]["extractive_spans"]
        for a in question["annotations"]
        if not a["answer"]["unanswerable"] and a["answer"]["extractive_spans"]
    ]
    if not refs:
        return None
    norm = [normalized(t) for t in texts]
    fractions = [
        sum(any(normalized(span) in t for t in norm) for span in spans) / len(spans)
        for spans in refs
    ]
    return {
        "complete": any(x == 1 for x in fractions),
        "fraction": max(fractions),
        "per_annotator_fractions": fractions,
    }


def signature(passage):
    return {
        "path": str(passage["path"]),
        "part": passage["part"],
        "text": passage["text"],
    }


def percentile(values, p):
    values = sorted(values)
    k = (len(values) - 1) * p
    i = int(k)
    return values[i] + (values[min(i + 1, len(values) - 1)] - values[i]) * (k - i)


def paper_bootstrap(rows):
    papers = sorted({r["paper"] for r in rows})
    groups = {
        p: [r for r in rows if r["paper"] == p and r["baseline_score"] is not None]
        for p in papers
    }
    rng = random.Random(20261211)
    complete, fraction = [], []
    for _ in range(10000):
        sample = [r for p in rng.choices(papers, k=len(papers)) for r in groups[p]]
        if sample:
            complete.append(
                statistics.mean(
                    int(r["candidate_score"]["complete"])
                    - int(r["baseline_score"]["complete"])
                    for r in sample
                )
            )
            fraction.append(
                statistics.mean(
                    r["candidate_score"]["fraction"] - r["baseline_score"]["fraction"]
                    for r in sample
                )
            )
    return {
        "paper_clusters": len(papers),
        "resamples": 10000,
        "seed": 20261211,
        "complete_delta_percentile95": [
            percentile(complete, 0.025),
            percentile(complete, 0.975),
        ],
        "fraction_delta_percentile95": [
            percentile(fraction, 0.025),
            percentile(fraction, 0.975),
        ],
        "limit": "Conditional small fixed-paper cluster resampling; not semantic accuracy, population coverage or SOTA inference.",
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--selection", type=Path, required=True)
    parser.add_argument("--canonical", type=Path, required=True)
    parser.add_argument("--baseline", type=Path, required=True)
    parser.add_argument("--candidate", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    selection = json.loads(args.selection.read_text())
    gold = {q["id"]: (p["id"], q) for p in selection["papers"] for q in p["questions"]}
    baseline = json.loads(args.baseline.read_text())
    candidate = json.loads(args.candidate.read_text())
    old = {r["id"]: r for r in baseline["rows"]}
    new = {r["id"]: r for r in candidate["rows"]}
    assert set(old) == set(new) == set(gold)
    assert baseline["run"]["documents"] == candidate["run"]["documents"], (
        "Frozen source bytes changed"
    )
    availability = json.loads((args.selection.parent / "availability.json").read_text())
    expected_source_sha = {r["file"]: r["sha256"] for r in availability}
    canonical = json.loads(args.canonical.read_text())
    pages = {
        (d["file"] + ".pdf", p["physical_page"]): p["text"].encode()
        for d in canonical
        for p in d["pages"]
    }
    doc_pages = collections.defaultdict(list)
    for (name, _), text in pages.items():
        doc_pages[name].append(text.decode())
    rows = []
    violations = []
    for id, (paper, q) in gold.items():
        a, b = old[id], new[id]
        assert a["question"] == b["question"] == q["question"]
        ap, bp = a.get("prepared_passages", []), b.get("prepared_passages", [])
        assert all(Path(p["path"]).name == paper + "v1.pdf" for p in ap + bp), (
            "Wrong given-paper source"
        )
        for run, r in [(baseline, a), (candidate, b)]:
            assert (
                run["run"]["documents"][r["group"] + "/" + paper + "v1.pdf"]
                == expected_source_sha[paper + "v1.pdf"]
            )
        prefix = len(bp) >= len(ap) and list(map(signature, ap)) == list(
            map(signature, bp[: len(ap)])
        )
        additions = bp[len(ap) :] if prefix else []
        old_signatures = list(map(signature, ap))
        new_signatures = list(map(signature, bp))
        novel = [p for p in bp if signature(p) not in old_signatures]
        removed = [p for p in ap if signature(p) not in new_signatures]
        common_prefix = 0
        for left, right in zip(old_signatures, new_signatures):
            if left != right:
                break
            common_prefix += 1
        old_tables = [signature(p) for p in ap if "pdf-table" in p["part"]]
        tables_retained = all(p in list(map(signature, bp)) for p in old_tables)
        added_checks = []
        for p in novel:
            loc = p["part"].get("pdf")
            exact = False
            if loc:
                r = loc["byte_range"]
                exact = (
                    pages[Path(p["path"]).name, loc["page"]][r["start"] : r["end"]]
                    == p["text"].encode()
                )
            added_checks.append(
                {
                    "path": p["path"],
                    "part": p["part"],
                    "bytes": len(p["text"].encode()),
                    "canonical_utf8_range_exact": exact,
                }
            )
        byte_count = sum(len(p["text"].encode()) for p in bp)
        checks = {
            "old_exact_ordered_prefix": prefix,
            "at_most_one_addition": prefix and len(additions) <= 1,
            "all_added_canonical_ranges_exact": all(
                c["canonical_utf8_range_exact"] for c in added_checks
            ),
            "all_old_typed_tables_retained": tables_retained,
            "within_4800_bytes": byte_count <= 4800,
            "within_six_passages": len(bp) <= 6,
        }
        for check, ok in checks.items():
            if not ok:
                violations.append({"id": id, "paper": paper, "check": check})
        bs = reference_score(q, [p["text"] for p in ap])
        cs = reference_score(q, [p["text"] for p in bp])
        available = reference_score(q, doc_pages[paper + "v1.pdf"])
        transition = (
            None
            if bs is None
            else "improved"
            if cs["complete"] and not bs["complete"]
            else "regressed"
            if bs["complete"] and not cs["complete"]
            else "unchanged"
        )
        rows.append(
            {
                "id": id,
                "paper": paper,
                "question": q["question"],
                "mode": b["mode"],
                "baseline_score": bs,
                "candidate_score": cs,
                "canonical_page_reference_available": available,
                "complete_transition": transition,
                "fraction_delta": None
                if bs is None
                else cs["fraction"] - bs["fraction"],
                "sanity": checks,
                "old_passages": len(ap),
                "common_prefix_passages": common_prefix,
                "novel_passage_count": len(novel),
                "removed_passage_count": len(removed),
                "new_passages": len(bp),
                "added": added_checks,
                "baseline_bytes": sum(len(p["text"].encode()) for p in ap),
                "candidate_bytes": byte_count,
            }
        )
    eligible = [r for r in rows if r["baseline_score"] is not None]
    by_paper = {}
    for paper in sorted({r["paper"] for r in rows}):
        rs = [r for r in eligible if r["paper"] == paper]
        by_paper[paper] = {
            "eligible": len(rs),
            "baseline_complete": sum(r["baseline_score"]["complete"] for r in rs),
            "candidate_complete": sum(r["candidate_score"]["complete"] for r in rs),
            "mean_fraction_delta": statistics.mean(r["fraction_delta"] for r in rs)
            if rs
            else None,
        }
    summary = {
        "all_original_questions": len(rows),
        "papers": len(selection["papers"]),
        "extractive_eligible": len(eligible),
        "other_questions_retained": len(rows) - len(eligible),
        "baseline_complete": sum(r["baseline_score"]["complete"] for r in eligible),
        "candidate_complete": sum(r["candidate_score"]["complete"] for r in eligible),
        "baseline_mean_same_annotator_span_fraction": statistics.mean(
            r["baseline_score"]["fraction"] for r in eligible
        ),
        "candidate_mean_same_annotator_span_fraction": statistics.mean(
            r["candidate_score"]["fraction"] for r in eligible
        ),
        "canonical_page_source_available_complete": sum(
            r["canonical_page_reference_available"]["complete"] for r in eligible
        ),
        "complete_transitions": dict(
            collections.Counter(r["complete_transition"] for r in eligible)
        ),
        "fraction_improved": sum(r["fraction_delta"] > 0 for r in eligible),
        "fraction_regressed": sum(r["fraction_delta"] < 0 for r in eligible),
        "rows_with_novel_passage": sum(bool(r["added"]) for r in rows),
        "rows_with_append": sum(
            bool(r["added"]) and r["sanity"]["old_exact_ordered_prefix"] for r in rows
        ),
        "rows_with_exact_old_prefix": sum(
            r["sanity"]["old_exact_ordered_prefix"] for r in rows
        ),
        "novel_passages": sum(r["novel_passage_count"] for r in rows),
        "removed_passages": sum(r["removed_passage_count"] for r in rows),
        "max_novel_passages_per_question": max(r["novel_passage_count"] for r in rows),
        "all_novel_canonical_ranges_exact": all(
            r["sanity"]["all_added_canonical_ranges_exact"] for r in rows
        ),
        "added_ranges": sum(len(r["added"]) for r in rows),
        "sanity_violations": len(violations),
    }
    sha = lambda p: hashlib.sha256(p.read_bytes()).hexdigest()
    args.output.write_text(
        json.dumps(
            {
                "scope": "Frozen same-annotator reference coverage, casefold plus whitespace collapse, each span wholly inside one actual prepared passage. Complete means all spans of at least one answerable original annotation; fraction is the best single-annotator fraction, never a union across annotators. This is lexical reference coverage, not semantic answer/evidence correctness. Canonical source availability is representation-specific, not a universal answerability ceiling.",
                "selection_sha256": sha(args.selection),
                "baseline_sha256": sha(args.baseline),
                "candidate_sha256": sha(args.candidate),
                "canonical_sha256": sha(args.canonical),
                "source_hash_manifests_equal_and_pinned": True,
                "summary": summary,
                "by_paper": by_paper,
                "paper_cluster_bootstrap": paper_bootstrap(rows),
                "violations": violations,
                "rows": rows,
                "limitations": [
                    "Published extractive spans may contain placeholders or differ from pinned v1 wording; all eligible labels remain in the denominator.",
                    "No-extractive, yes/no and free-form questions remain retained but are not assigned automatic semantic accuracy.",
                    "A new passage may contain a reference substring in the wrong relation. Source-byte and budget checks do not establish answer correctness.",
                ],
            },
            ensure_ascii=False,
            indent=2,
        )
        + "\n"
    )
    print(json.dumps(summary, indent=2))


if __name__ == "__main__":
    main()
