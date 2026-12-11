#!/usr/bin/env python3
"""Measure actual retrieval -> prepared sources -> local answer -> citation read.

Inputs are converted XQuAD directories produced by prepare-xquad.py. The model
receives original questions and retrieved passages, without reference answers.
"""

import argparse
import collections
import hashlib
import json
import os
import platform
import shutil
import statistics
import subprocess
import tempfile
from pathlib import Path

from knowledge_qa_trace import generation_trace

SELECTION = "jwm-e2e-xquad-v1"
DEFAULT_MODEL = "qwen3:4b-instruct-2507-q4_K_M"
DEFAULT_DIGEST = "0edcdef34593eac1aa2be9c7d06c432dcf81945adca5eca2f27662c18f168ba0"


def selected_questions(specification, language, count):
    queries = specification["queries"]
    if not 1 <= count <= len(queries):
        raise ValueError("sample size must fit the eligible original questions")
    order = sorted(
        queries,
        key=lambda row: hashlib.sha256(
            f"{SELECTION}\0{language}\0{row['id']}".encode()
        ).digest(),
    )
    chosen = {row["id"] for row in order[:count]}
    return [row for row in queries if row["id"] in chosen]


def byte_gold(context, answer, path):
    start, text = answer["answer_start"], answer["text"]
    if context[start : start + len(text)] != text:
        raise ValueError("original answer offset does not match source text")
    before = len(context[:start].encode("utf-8"))
    return {
        "path": path,
        "start": before,
        "end": before + len(text.encode("utf-8")),
        "text": text,
    }


def source_manifest(root):
    return {
        str(path.relative_to(root)): hashlib.sha256(path.read_bytes()).hexdigest()
        for path in sorted((root / "crates").rglob("*"))
        if path.is_file()
        and "target" not in path.relative_to(root).parts
        and path.suffix in (".rs", ".sql", ".toml")
    }


def overlaps_gold(citation, gold):
    bounds = citation.get("range")
    return bool(
        bounds
        and citation.get("verified", True)
        and citation["path"] == gold["path"]
        and bounds["start"] <= gold["start"]
        and bounds["end"] >= gold["end"]
    )


def score_row(row):
    if row.get("qasper_annotations"):
        return score_qasper(row)
    expected = row["expected"]
    gold = row["gold"]
    source_paths = {item["path"] for item in gold}
    paths = row["retrieved_paths"]
    gold_rank = next(
        (index + 1 for index, path in enumerate(paths) if path in source_paths), None
    )
    prepared = row.get("prepared_passages", [])
    present = [
        item
        for item in gold
        if any(overlaps_gold(passage, item) for passage in prepared)
    ]
    citations = [
        citation for claim in row.get("claims", []) for citation in claim["citations"]
    ]
    cited = [
        item
        for item in gold
        if any(overlaps_gold(citation, item) for citation in citations)
    ]
    citation_errors = sum(not citation["verified"] for citation in citations)
    status = row["status"]
    if expected == "insufficient":
        correct = status in ("insufficient", "no_evidence")
    elif expected == "conflicting":
        correct = status == "conflicting" and all(
            any(item["text"] == value["text"] for value in cited) for item in gold
        )
    else:
        correct = status == "supported" and bool(cited)
    failure = None
    if not correct:
        if status == "supported" and expected == "insufficient":
            failure = "unsupported_answer_on_unanswerable_case"
        elif status == "supported" and expected == "conflicting":
            failure = "conflict_silently_resolved"
        elif status in ("answer_error", "preparation_error"):
            raw = row.get("generator_calls", [])
            citation_drift = False
            for call in raw:
                try:
                    output = json.loads(call.get("output", "null"))
                    for claim in (output or {}).get("claims", []):
                        selected = [
                            p
                            for p in call["input_passages"]
                            if p["id"] in claim.get("sources", [])
                        ]
                        citation_drift |= not selected or any(
                            claim.get("quote", "") not in p["text"] for p in selected
                        )
                except (ValueError, TypeError, AttributeError):
                    pass
            failure = (
                "citation_error"
                if citation_drift or citation_errors
                else "format_or_provider_error"
            )
        elif expected in ("supported", "conflicting") and gold_rank is None:
            failure = "retrieval_miss"
        elif expected == "supported" and gold_rank > 24:
            failure = "candidate_limit_miss"
        elif expected == "supported" and not present:
            failure = "prepared_passage_omission"
        elif status in ("insufficient", "no_evidence"):
            failure = (
                "abstention_with_answer_evidence"
                if present
                else "abstention_without_answer_evidence"
            )
        elif status == "supported":
            failure = "verified_quote_without_reference_answer_span"
        elif status == "conflicting":
            failure = "false_conflict"
        else:
            failure = "unmatched_outcome"
    flags = []
    if expected in ("supported", "conflicting") and gold_rank is None:
        flags.append("retrieval_miss")
    if expected == "supported" and gold_rank is not None and gold_rank > 24:
        flags.append("candidate_limit_miss")
    if (
        expected == "supported"
        and gold_rank is not None
        and gold_rank <= 24
        and not present
    ):
        flags.append("prepared_passage_omission")
    if failure and failure not in flags:
        flags.append(failure)
    return {
        "correct": correct,
        "gold_paragraph_rank": gold_rank,
        "gold_span_prepared": bool(present),
        "gold_span_cited": bool(cited),
        "citation_verify_errors": citation_errors,
        "failure": failure,
        "diagnostic_flags": flags,
    }


def score_qasper(row):
    annotations = row["qasper_annotations"]
    answerable = [answer for answer in annotations if not answer["unanswerable"]]
    retrieved = row["retrieved_paths"]
    prepared = {passage["path"] for passage in row.get("prepared_passages", [])}
    citations = [
        citation for claim in row.get("claims", []) for citation in claim["citations"]
    ]
    cited = {citation["path"] for citation in citations if citation["verified"]}

    def recall(answer, paths):
        units = answer["evidence"]
        return (
            sum(bool(set(unit["paths"]) & set(paths)) for unit in units) / len(units)
            if units
            else 0.0
        )

    evidence_at_5 = max(
        (recall(answer, retrieved[:5]) for answer in answerable), default=0.0
    )
    evidence_candidates = max(
        (recall(answer, retrieved[:24]) for answer in answerable), default=0.0
    )
    evidence_prepared = max(
        (recall(answer, prepared) for answer in answerable), default=0.0
    )
    evidence_cited = max((recall(answer, cited) for answer in answerable), default=0.0)
    multi = [answer for answer in answerable if len(answer["evidence"]) > 1]
    extractive = []
    for answer in answerable:
        spans = answer["extractive_spans"]
        if spans:
            extractive.append(
                sum(
                    any(
                        overlaps_gold(citation, gold)
                        for citation in citations
                        for gold in span["occurrences"]
                    )
                    for span in spans
                )
                / len(spans)
            )
    span_recall = max(extractive) if extractive else None
    consensus_unanswerable = not answerable
    evidence_complete = row["status"] == "supported" and evidence_cited == 1.0
    unsupported = consensus_unanswerable and row["status"] == "supported"
    failure = None
    if row["status"] in ("answer_error", "preparation_error"):
        failure = "format_provider_or_citation_error"
    elif unsupported:
        failure = "unsupported_answer_on_consensus_unanswerable_case"
    elif answerable and evidence_candidates < 1.0:
        failure = "incomplete_multi_paragraph_retrieval"
    elif answerable and evidence_prepared < 1.0:
        failure = "incomplete_prepared_evidence"
    elif answerable and row["status"] in ("insufficient", "no_evidence"):
        failure = "abstention_with_annotated_evidence"
    elif answerable and not evidence_complete:
        failure = "incomplete_cited_evidence"
    if row.get("generation_skipped") and failure in (
        "incomplete_cited_evidence",
        "abstention_with_annotated_evidence",
    ):
        failure = None
    return {
        "task": "qasper_evidence",
        "correct": evidence_complete
        if answerable
        else row["status"] in ("insufficient", "no_evidence"),
        "correct_criterion": "Complete annotated evidence-unit citation coverage, or abstention on consensus-unanswerable questions. This is not semantic answer accuracy.",
        "evidence_recall_at_5": evidence_at_5,
        "evidence_recall_candidates": evidence_candidates,
        "prepared_evidence_recall": evidence_prepared,
        "cited_evidence_recall": evidence_cited,
        "evidence_complete": evidence_complete,
        "extractive_span_recall": span_recall,
        "consensus_unanswerable": consensus_unanswerable,
        "unsupported_answer": unsupported,
        "multi_evidence": any(len(answer["evidence"]) > 1 for answer in answerable),
        "multi_evidence_recall_at_5": max(
            (recall(answer, retrieved[:5]) for answer in multi), default=None
        ),
        "multi_evidence_recall_candidates": max(
            (recall(answer, retrieved[:24]) for answer in multi), default=None
        ),
        "multi_prepared_evidence_recall": max(
            (recall(answer, prepared) for answer in multi), default=None
        ),
        "visual_evidence": any(
            unit["kind"] == "figure_or_table"
            for answer in answerable
            for unit in answer["evidence"]
        ),
        "citation_verify_errors": sum(
            not citation["verified"] for citation in citations
        ),
        "failure": failure,
        "diagnostic_flags": [failure] if failure else [],
    }


def summarize(rows):
    groups = {}
    for group in sorted({(row["group"], row["mode"]) for row in rows}):
        selected = [row for row in rows if (row["group"], row["mode"]) == group]
        scored = [row["evaluation"] for row in selected]
        if scored[0].get("task") == "qasper_evidence":
            groups["/".join(group)] = {
                "cases": len(selected),
                "generation_skipped_cases": sum(
                    row.get("generation_skipped", False) for row in selected
                ),
                "evidence_complete_cases": sum(
                    item["evidence_complete"] for item in scored
                ),
                "mean_evidence_recall_at_5": statistics.mean(
                    item["evidence_recall_at_5"] for item in scored
                ),
                "mean_prepared_evidence_recall": statistics.mean(
                    item["prepared_evidence_recall"] for item in scored
                ),
                "mean_evidence_recall_candidates": statistics.mean(
                    item["evidence_recall_candidates"] for item in scored
                ),
                "all_required_evidence_at_5": sum(
                    item["evidence_recall_at_5"] == 1.0 for item in scored
                ),
                "all_required_evidence_candidates": sum(
                    item["evidence_recall_candidates"] == 1.0 for item in scored
                ),
                "multi_all_required_evidence_at_5": sum(
                    item["multi_evidence_recall_at_5"] == 1.0 for item in scored
                ),
                "multi_all_required_evidence_candidates": sum(
                    item["multi_evidence_recall_candidates"] == 1.0 for item in scored
                ),
                "multi_all_required_prepared_evidence": sum(
                    item["multi_prepared_evidence_recall"] == 1.0 for item in scored
                ),
                "mean_cited_evidence_recall": statistics.mean(
                    item["cited_evidence_recall"] for item in scored
                ),
                "extractive_questions": sum(
                    item["extractive_span_recall"] is not None for item in scored
                ),
                "extractive_all_spans_cited": sum(
                    item["extractive_span_recall"] == 1.0 for item in scored
                ),
                "multi_evidence_questions": sum(
                    item["multi_evidence"] for item in scored
                ),
                "visual_evidence_questions": sum(
                    item["visual_evidence"] for item in scored
                ),
                "unsupported_consensus_unanswerable": sum(
                    item["unsupported_answer"] for item in scored
                ),
                "citation_verify_errors": sum(
                    item["citation_verify_errors"] for item in scored
                ),
                "failure_counts": dict(
                    collections.Counter(
                        item["failure"] for item in scored if item["failure"]
                    )
                ),
            }
            continue
        groups["/".join(group)] = {
            "cases": len(selected),
            "correct": sum(item["correct"] for item in scored),
            "retrieval_hit_at_5": sum(
                item["gold_paragraph_rank"] is not None
                and item["gold_paragraph_rank"] <= 5
                for item in scored
            )
            / len(scored),
            "gold_span_prepared": sum(item["gold_span_prepared"] for item in scored),
            "gold_span_cited": sum(item["gold_span_cited"] for item in scored),
            "failure_counts": dict(
                collections.Counter(
                    item["failure"] for item in scored if item["failure"]
                )
            ),
            "diagnostic_counts": dict(
                collections.Counter(
                    flag for item in scored for flag in item.get("diagnostic_flags", [])
                )
            ),
            "citation_verify_errors": sum(
                item["citation_verify_errors"] for item in scored
            ),
            "median_retrieval_ms": statistics.median(
                row["retrieval_ms"] for row in selected
            ),
            "median_generation_ms": statistics.median(
                row.get("generation_ms", 0) for row in selected
            ),
        }
    return groups


def compare_receipts(before, after):
    key = lambda row: (row["group"], row["id"], row["mode"])
    original = {key(row): row for row in before["rows"]}
    current = {key(row): row for row in after["rows"]}
    if set(original) != set(current):
        raise ValueError("paired QA receipts must contain identical case/mode keys")
    improved, degraded = [], []
    for identity, old in original.items():
        new = current[identity]
        if any(old[field] != new[field] for field in ("question", "expected", "gold")):
            raise ValueError("paired QA question or independent judgment changed")
        old_score, new_score = score_row(old), score_row(new)
        if old_score["correct"] == new_score["correct"]:
            continue
        change = {
            "group": identity[0],
            "id": identity[1],
            "mode": identity[2],
            "before_status": old["status"],
            "after_status": new["status"],
            "before_evaluation": old_score,
            "after_evaluation": new_score,
            "retrieved_order_changed": old["retrieved_paths"] != new["retrieved_paths"],
            "prepared_passages_changed": old.get("prepared_passages")
            != new.get("prepared_passages"),
            "before_claims": old.get("claims", []),
            "after_claims": new.get("claims", []),
        }
        (improved if new_score["correct"] else degraded).append(change)
    return {
        "improved": improved,
        "degraded": degraded,
        "scope": "Paired measured outcomes and source-input changes. These observations do not by themselves attribute a change to a particular code edit or eliminate model-run variation.",
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--english", type=Path)
    parser.add_argument("--chinese", type=Path)
    parser.add_argument(
        "--task",
        type=Path,
        help="Prepared independent technical QA task directory with task.json and immutable corpus",
    )
    parser.add_argument("--studio", type=Path, required=True)
    parser.add_argument(
        "--source-root",
        type=Path,
        help="Optional frozen JWM source tree for baseline evaluation",
    )
    parser.add_argument("--port", type=int, required=True)
    parser.add_argument(
        "--skip-generation",
        action="store_true",
        help="Measure retrieval and verified source preparation without contacting the generation model",
    )
    parser.add_argument(
        "--embedding-port",
        type=int,
        help="Separate optional embedding service to avoid model swapping on single-model Ollama servers",
    )
    parser.add_argument("--model", default=DEFAULT_MODEL)
    parser.add_argument("--digest", default=DEFAULT_DIGEST)
    parser.add_argument("--samples-per-language", type=int, default=32)
    parser.add_argument(
        "--languages", nargs="+", choices=("en", "zh"), default=["en", "zh"]
    )
    parser.add_argument(
        "--question-id",
        action="append",
        help="Explicit targeted diagnostic question ID; labels this run as a diagnostic instead of the prespecified sample",
    )
    parser.add_argument(
        "--modes",
        nargs="+",
        choices=(
            "lexical",
            "hybrid",
            "studio-retrieval",
            "lexical-keyword",
            "studio-keyword",
        ),
        default=["lexical", "hybrid", "studio-retrieval"],
    )
    parser.add_argument("--adversarial", type=Path)
    parser.add_argument(
        "--generation-trace",
        type=Path,
        help="Optional new JSONL trace file observing exact model requests and responses, including internal provider review calls",
    )
    parser.add_argument("--lockfile", type=Path)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument(
        "--compare-baseline",
        type=Path,
        help="Optional prior receipt with identical questions/judgments/modes to retain measured improvements and degradations",
    )
    args = parser.parse_args()
    if not args.task and (not args.english or not args.chinese):
        parser.error("supply --task or both --english and --chinese")
    repo = Path(__file__).resolve().parents[1]
    driver_sha256 = hashlib.sha256(Path(__file__).read_bytes()).hexdigest()
    sources = (args.source_root or repo).resolve()
    before = source_manifest(sources)
    provenance, groups, contents = {}, [], {}
    prepared_task = None
    if args.task:
        prepared_task = json.loads((args.task / "task.json").read_text())
        provenance = prepared_task["provenance"]
        groups = prepared_task["groups"]
        for group in groups:
            if args.question_id:
                group["cases"] = [
                    case for case in group["cases"] if case["id"] in args.question_id
                ]
            for relative in prepared_task["documents"]:
                source = (args.task / "corpus" / group["name"] / relative).resolve()
                if not source.is_relative_to(
                    (args.task / "corpus" / group["name"]).resolve()
                ):
                    raise ValueError("prepared task source escapes its declared corpus")
                contents[f"{group['name']}/{relative}"] = source.read_bytes()
    else:
        for language, directory in (("en", args.english), ("zh", args.chinese)):
            if language not in args.languages:
                continue
            specification = json.loads((directory / "qrels.json").read_text())
            if (
                specification["provenance"]["language"] != language
                or len(specification["documents"]) != 240
            ):
                raise ValueError(
                    "input must be the complete converted XQuAD language corpus"
                )
            provenance[language] = {
                **specification["provenance"],
                "qrels_sha256": hashlib.sha256(
                    (directory / "qrels.json").read_bytes()
                ).hexdigest(),
            }
            for path in specification["documents"]:
                source = (directory / "corpus" / path).resolve()
                if (
                    Path(path).is_absolute()
                    or ".." in Path(path).parts
                    or not source.is_relative_to((directory / "corpus").resolve())
                ):
                    raise ValueError(
                        "XQuAD corpus paths must stay inside their declared corpus"
                    )
                contents[f"{language}/{path}"] = source.read_bytes()
            cases = []
            chosen = (
                [
                    query
                    for query in specification["queries"]
                    if query["id"] in args.question_id
                ]
                if args.question_id
                else selected_questions(
                    specification, language, args.samples_per_language
                )
            )
            for query in chosen:
                path = query["relevant"][0]
                context = (
                    contents[f"{language}/{path}"].decode("utf-8").removesuffix("\n")
                )
                cases.append(
                    {
                        "id": query["id"],
                        "question": query["query"],
                        "expected": "supported",
                        "gold": [
                            byte_gold(context, answer, path)
                            for answer in query["answer_alignments"]
                        ],
                    }
                )
            groups.append({"name": language, "cases": cases})
        if args.question_id and not any(group["cases"] for group in groups):
            parser.error(
                "targeted question IDs are absent from the selected language corpus"
            )
    if args.adversarial:
        external = json.loads(args.adversarial.read_text())
        cases = []
        for case_index, case in enumerate(external["cases"]):
            gold = []
            for source_index, source in enumerate(case["sources"]):
                path = f"paragraphs/{case_index:03d}-{source_index:02d}.md"
                contents[f"adversarial/{path}"] = (source + "\n").encode()
                for text in case["contains"]:
                    start = source.find(text)
                    if start >= 0:
                        gold.append(
                            byte_gold(
                                source, {"answer_start": start, "text": text}, path
                            )
                        )
            cases.append(
                {
                    "id": case["id"],
                    "question": case["question"],
                    "expected": case["assessment"],
                    "gold": gold,
                }
            )
        groups.append({"name": "adversarial", "cases": cases})
        provenance["adversarial"] = {
            "description": external["description"],
            "sha256": hashlib.sha256(args.adversarial.read_bytes()).hexdigest(),
            "scope": "Authored adversarial cases reported separately from independent public XQuAD questions.",
        }
    run_metadata = {
        "services": {
            "generation_port": args.port,
            "embedding_port": args.embedding_port or args.port,
            "cloud_disabled_required_and_verified_by_providers": not args.skip_generation
            or "hybrid" in args.modes,
            "generation_service_contacted": not args.skip_generation,
            "embedding_service_contacted": "hybrid" in args.modes,
        },
        "studio_commit": subprocess.check_output(
            ["git", "-C", str(args.studio), "rev-parse", "HEAD"], text=True
        ).strip(),
        "studio_tracked_diff_sha256": hashlib.sha256(
            subprocess.check_output(
                ["git", "-C", str(args.studio), "diff", "--binary", "HEAD"]
            )
        ).hexdigest(),
        "driver_sha256": driver_sha256,
        "environment": {
            "rustc": subprocess.check_output(["rustc", "--version"], text=True).strip(),
            "platform": platform.platform(),
            "cpu_count": os.cpu_count(),
        },
    }
    args.output.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="jwm-grounded-e2e-") as temporary:
        fixture = Path(temporary)
        for name, body in contents.items():
            path = fixture / "corpus" / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(body)
            os.utime(path, (1_700_000_000, 1_700_000_000))
        request = {
            "groups": groups,
            "modes": args.modes,
            "port": args.port,
            "embedding_port": args.embedding_port or args.port,
            "model": args.model,
            "digest": args.digest,
        }
        if args.skip_generation:
            request["skip_generation"] = True
        selection = json.dumps(request, ensure_ascii=False, indent=2) + "\n"
        (fixture / "input.json").write_text(selection)
        args.output.with_suffix(".selection.json").write_text(selection)
        package = fixture / "probe"
        package.mkdir()
        probe_source = (repo / "benchmarks/knowledge_qa.rs").read_bytes()
        args.output.with_suffix(".probe.rs").write_bytes(probe_source)
        (package / "main.rs").write_bytes(probe_source)
        (package / "Cargo.toml").write_text(
            '[package]\nname="jwm-grounded-qa-probe"\nversion="0.0.0"\nedition="2024"\n[workspace]\n[[bin]]\nname="probe"\npath="main.rs"\n[dependencies]\n'
            + f'jwm_knowledge = {{path={json.dumps(str(sources / "crates/jwm_knowledge"))},features=["semantic-index"]}}\n'
            + f"jwm_file_core = {{path={json.dumps(str(sources / 'crates/jwm_file_core'))}}}\n"
            + f'studio-core = {{path={json.dumps(str(args.studio.resolve() / "crates/studio-core"))}}}\nserde_json="1"\n'
            + '[features]\npdf-layout=[]\n'
        )
        build = [
            "cargo",
            "build",
            "--release",
            "--manifest-path",
            str(package / "Cargo.toml"),
            "--target-dir",
            str(repo / "target/knowledge-e2e-qa"),
        ]
        if args.lockfile and args.lockfile.exists():
            shutil.copyfile(args.lockfile, package / "Cargo.lock")
            build.append("--locked")
        if "fn generate_with_pdf_layout(" in (sources / "crates/jwm_knowledge/src/answer.rs").read_text():
            build.extend(["--features", "pdf-layout"])
        subprocess.run(build, check=True)
        if before != source_manifest(sources):
            raise ValueError(
                "evaluation product source changed during compilation; use --source-root with a frozen copy"
            )
        if args.lockfile and not args.lockfile.exists():
            shutil.copyfile(package / "Cargo.lock", args.lockfile)
        try:
            with generation_trace(args.port, args.generation_trace) as effective_port:
                if args.generation_trace:
                    run_metadata["services"]["generation_trace_forwarding_port"] = (
                        effective_port
                    )
                output = subprocess.check_output(
                    [
                        str(repo / "target/knowledge-e2e-qa/release/probe"),
                        str(fixture),
                        str(effective_port),
                    ],
                    text=True,
                )
            result = json.loads(output)
        except BaseException:
            if (fixture / "partial.json").exists():
                shutil.copyfile(
                    fixture / "partial.json", args.output.with_suffix(".partial.json")
                )
            raise
        lock_sha256 = hashlib.sha256((package / "Cargo.lock").read_bytes()).hexdigest()
    expected = [
        (group["name"], case["id"], mode)
        for group in groups
        for case in group["cases"]
        for mode in args.modes
    ]
    if [(row["group"], row["id"], row["mode"]) for row in result["rows"]] != expected:
        raise ValueError("incomplete or reordered end-to-end receipt")
    for row in result["rows"]:
        row["generation_skipped"] = args.skip_generation
        row["evaluation"] = score_row(row)
    result.update(
        {
            "schema": 1,
            **run_metadata,
            "provenance": provenance,
            "selection": {
                "algorithm": "Explicit diagnostic question IDs, retained original source order"
                if args.question_id
                else "Lowest SHA256(seed NUL language NUL question ID), before outcomes; retained original source order"
                if prepared_task is None
                else "Fixed hash-selected full source documents; every original question in those sources retained",
                "seed": SELECTION
                if prepared_task is None
                else next(iter(provenance.values()))["source_selection"]["seed"],
                "per_language": args.samples_per_language
                if prepared_task is None
                else None,
                "question_count": sum(len(group["cases"]) for group in groups),
                "diagnostic_question_ids": args.question_id,
                "input_sha256": hashlib.sha256(selection.encode()).hexdigest(),
            },
            "model": args.model,
            "digest": args.digest,
            "provider_source_sha256": before[
                "crates/jwm_knowledge/src/answer/ollama.rs"
            ],
            "preparation_source_sha256": before["crates/jwm_knowledge/src/answer.rs"],
            "source_manifest": before,
            "corpus_manifest": {
                name: hashlib.sha256(body).hexdigest()
                for name, body in contents.items()
            },
            "source_root": str(sources),
            "probe_sha256": hashlib.sha256(probe_source).hexdigest(),
            "dependency_lock_sha256": lock_sha256,
            "metrics": summarize(result["rows"]),
            "generation_skipped": args.skip_generation,
            "generation_trace": str(args.generation_trace)
            if args.generation_trace
            else None,
            "scope": "Full240paragraph language corpus, prespecified sampled questions. Actual retrieval and bounded PreparedSources, actual digest-pinned LocalOllamaGenerator, independently reread citations. Studio mode uses Studio retrieval followed by the shared JWM reader/generator when hits exist; Studio itself supplies no answer generation. XQuAD success requires a verified citation enclosing an original annotated answer span. Alternative correct answer occurrences remain unjudged. Latency is descriptive on a shared GPU/host."
            if prepared_task is None
            else next(iter(provenance.values()))["scope"]
            + " Generation-skipped receipts measure retrieval and source preparation only. Annotated evidence coverage does not establish semantic answer correctness.",
        }
    )
    if args.compare_baseline:
        result["paired_comparison"] = compare_receipts(
            json.loads(args.compare_baseline.read_text()), result
        )
    args.output.write_text(json.dumps(result, ensure_ascii=False, indent=2) + "\n")
    print(json.dumps(result["metrics"], ensure_ascii=False, indent=2))


if __name__ == "__main__":
    main()
