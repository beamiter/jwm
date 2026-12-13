#!/usr/bin/env python3
"""Score source rank and grounded evidence from the shared QASPER corpus."""

import argparse
from collections import Counter, defaultdict
import hashlib
import json
from pathlib import Path
import runpy
import statistics


def read(path):
    return json.loads(path.read_bytes())


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def paper_name(path):
    return Path(path).name.removesuffix(".md")


def spans_for(question):
    return [
        entry["answer"]["extractive_spans"]
        for entry in question["annotations"]
        if not entry["answer"]["unanswerable"] and entry["answer"]["extractive_spans"]
    ]


def complete(references, excerpts, occurrence):
    if not references:
        return None
    return any(
        all(any(occurrence(span, excerpt) for excerpt in excerpts) for span in annotator)
        for annotator in references
    )


def score(row, question, expected_source, occurrence, verified_claim):
    assert row["question"] == question["question"]
    hits = [paper_name(path) for path in row["retrieved_paths"]]
    rank = hits.index(expected_source) + 1 if expected_source in hits else None
    label = spans_for(question)
    passages = row["prepared_passages"]
    reserve = row.get("reserve_source_id")
    assert reserve is None or reserve == len(passages)
    primary = passages if reserve is None else passages[:-1]

    def from_expected_source(excerpts):
        return [item["text"] for item in excerpts if paper_name(item["path"]) == expected_source]

    claims = row.get("claims", [])
    verified = bool(claims) and all(verified_claim(claim) for claim in claims)
    evidence = [
        cite["quote"]
        for claim in claims for cite in claim["citations"]
        if paper_name(cite["path"]) == expected_source
    ] if verified and row["status"] == "supported" else []
    unanswerable = all(a["answer"]["unanswerable"] for a in question["annotations"])
    return {
        "id": row["id"],
        "expected_source": expected_source,
        "rank": rank,
        "mode": row["mode"],
        "any_expected_source_prepared": bool(from_expected_source(primary)),
        "prepared_complete": complete(label, from_expected_source(primary), occurrence),
        "displayed_complete": complete(label, from_expected_source(passages), occurrence),
        "cited_complete": complete(label, evidence, occurrence),
        "supported_with_citation_to_expected_source": bool(evidence),
        "citation_error": bool(claims) and not verified,
        "status": row["status"],
        "consensus_unanswerable": unanswerable,
        "retrieval_ms": row["retrieval_ms"],
    }


def summarize(rows, generated):
    rank = [row["rank"] for row in rows]
    counts = {
        "questions": len(rows),
        "source_hit_counts": {
            str(k): sum(value is not None and value <= k for value in rank)
            for k in (1, 3, 5, 10)
        },
        "mean_reciprocal_source_rank": statistics.mean(1 / value if value else 0 for value in rank),
        "expected_source_prepared": sum(row["any_expected_source_prepared"] for row in rows),
        "extractive_eligible": sum(row["prepared_complete"] is not None for row in rows),
        "prepared_complete": sum(row["prepared_complete"] is True for row in rows),
        "displayed_complete": sum(row["displayed_complete"] is True for row in rows),
        "retrieval_median_ms": statistics.median(row["retrieval_ms"] for row in rows),
    }
    if generated:
        counts["answer"] = {
            "statuses": Counter(row["status"] for row in rows),
            "supported_with_citation_to_expected_source": sum(
                row["supported_with_citation_to_expected_source"] for row in rows
            ),
            "cited_complete": sum(row["cited_complete"] is True for row in rows),
            "citation_error_rows": sum(row["citation_error"] for row in rows),
            "consensus_unanswerable": sum(row["consensus_unanswerable"] for row in rows),
            "accepted_consensus_unanswerable": sum(
                row["consensus_unanswerable"] and row["status"] == "supported" for row in rows
            ),
        }
    return counts


def join_replay(source, contexts):
    by_arm = {}
    assert len(contexts) == len(source["run"]["contexts_sha256"])
    for arm, path in contexts:
        path = Path(path)
        assert arm not in by_arm and digest(path) == source["run"]["contexts_sha256"][arm]
        prep = read(path)
        assert prep["run"]["shared_corpus"] is True
        by_arm[arm] = {row["id"]: row for row in prep["rows"]}
        assert len(by_arm[arm]) == len(prep["rows"])
    rows = []
    for replay in source["rows"]:
        prepared = by_arm[replay["arm"]][replay["id"]]
        assert prepared["question"] == replay["question"]
        assert prepared.get("reserve_source_id") == replay.get("reserve_source_id")
        proofs = [
            {key: excerpt[key] for key in ("path", "part", "text")}
            for excerpt in prepared["prepared_passages"]
        ]
        assert proofs == replay["prepared_passages"]
        rows.append({
            **replay,
            "mode": replay["arm"],
            "retrieved_paths": prepared["retrieved_paths"],
            "retrieval_ms": prepared["retrieval_ms"],
        })
    return rows


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--selection", type=Path, required=True)
    parser.add_argument("--input", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--context", nargs=2, action="append", metavar=("ARM", "RECEIPT"),
                        help="Original preparation receipt for each arm of a generation replay")
    args = parser.parse_args()
    common = Path(__file__).with_name("score-qasper-grounded-generation.py")
    scoring = runpy.run_path(str(common))
    selection = read(args.selection)
    source = read(args.input)
    assert source["run"]["shared_corpus"] is True
    if args.context:
        assert source["run"]["selection_sha256"] == digest(args.selection)
        rows = join_replay(source, args.context)
        documents = source["run"]["source_pdf_sha256"]
    else:
        rows = source["rows"]
        documents = source["run"]["documents"]
    generated = bool(args.context) or source["run"]["generate"]
    questions = {
        question["id"]: (paper["id"] + paper["version"] + ".pdf", question)
        for paper in selection["papers"] for question in paper["questions"]
    }
    by_mode = defaultdict(list)
    for row in rows:
        expected, question = questions[row["id"]]
        by_mode[row["mode"]].append(score(
            row, question, expected, scoring["occurrence"], scoring["verified_claim"],
        ))
    for rows in by_mode.values():
        assert len(rows) == len(questions) and {row["id"] for row in rows} == questions.keys()
    result = {
        "scope": "Every question searches the same authorized paper collection. Source ranking uses the annotated paper. Reference-span completeness requires all spans from one annotator in the original expected paper, with each span in a single excerpt or verified citation. A reference match is not a semantic correctness judgment.",
        "selection_sha256": digest(args.selection),
        "receipt_sha256": digest(args.input),
        "corpus_documents": documents,
        "summary": {mode: summarize(rows, generated) for mode, rows in by_mode.items()},
        "details": dict(by_mode),
    }
    args.output.write_text(json.dumps(result, indent=2) + "\n")
    print(json.dumps(result["summary"], indent=2))


if __name__ == "__main__":
    main()
