#!/usr/bin/env python3
"""Prepare a fixed scientific-paper source split from the official QASPER archive.

Every paragraph and caption of each selected paper is retained. Questions,
answer types and evidence labels only annotate evaluation, never source setup.
"""

import argparse
import hashlib
import json
import os
import re
import tarfile
from pathlib import Path

ARCHIVE_SHA256 = "a28fdf966db827bcee3d873107d6b6669864fb7ca8fbf73a192f5e39191bdb5a"
DEV_SHA256 = "2ae7ee62a65b1c4225791c70de80c2aad4e8998cf1fd4f09a53103db4f21af93"
SEED = "jwm-qasper-sources-v1"
STOPWORDS = {
    "a",
    "an",
    "the",
    "is",
    "are",
    "was",
    "were",
    "be",
    "been",
    "being",
    "do",
    "does",
    "did",
    "can",
    "could",
    "will",
    "would",
    "should",
    "have",
    "has",
    "had",
    "what",
    "which",
    "who",
    "whom",
    "whose",
    "when",
    "where",
    "why",
    "how",
    "they",
    "their",
    "them",
    "we",
    "our",
    "this",
    "that",
    "these",
    "those",
    "it",
    "its",
    "of",
    "for",
    "from",
    "in",
    "on",
    "at",
    "to",
    "with",
    "by",
    "under",
    "between",
    "within",
    "during",
    "after",
    "before",
    "without",
    "and",
    "or",
    "as",
    "than",
    "about",
    "into",
    "over",
    "use",
    "used",
    "using",
    "paper",
    "authors",
    "proposed",
    "approach",
    "method",
    "model",
    "results",
    "compare",
    "compared",
    "many",
    "much",
}


def keyword_query(question, documents):
    """Choose one literal rare content word without examining relevance labels."""
    tokens = list(
        dict.fromkeys(
            token
            for token in re.findall(r"[A-Za-z0-9][A-Za-z0-9_.+-]*", question)
            if token.casefold() not in STOPWORDS and len(token) >= 3
        )
    )
    candidates = []
    for position, token in enumerate(tokens):
        count = sum(token.casefold() in text.casefold() for text in documents)
        if count:
            candidates.append((count, -len(token), position, token))
    if not candidates:
        return (tokens[0] if tokens else question.strip()), 0
    selected = min(candidates)
    return selected[-1], selected[0]


def convert(archive, output, papers=8):
    payload = archive.read_bytes()
    if hashlib.sha256(payload).hexdigest() != ARCHIVE_SHA256:
        raise ValueError("QASPER archive differs from the pinned official v0.3 source")
    with tarfile.open(archive, "r:gz") as source:
        member = source.getmember("qasper-dev-v0.3.json")
        if not member.isfile() or member.size > 20 * 1024 * 1024:
            raise ValueError("Unexpected QASPER development archive member")
        data = source.extractfile(member).read()
    if hashlib.sha256(data).hexdigest() != DEV_SHA256:
        raise ValueError("QASPER dev JSON checksum differs")
    dataset = json.loads(data)
    if len(dataset) != 281 or not 1 <= papers <= 20:
        raise ValueError("Expected official 281-paper split and 1–20 sources")
    selected = sorted(
        dataset,
        key=lambda identity: hashlib.sha256(f"{SEED}\0{identity}".encode()).digest(),
    )[:papers]
    documents, kinds, raw_units = {}, {}, {}
    for identity in selected:
        paper = dataset[identity]
        title = paper["title"]
        units = [("abstract", "Abstract", paper["abstract"])]
        for section in paper["full_text"]:
            units.extend(
                ("paragraph", section["section_name"], paragraph)
                for paragraph in section["paragraphs"]
            )
        units.extend(
            ("caption", item["file"], item["caption"])
            for item in paper["figures_and_tables"]
        )
        for index, (kind, label, text) in enumerate(units):
            path = f"{identity}/{kind}-{index:04d}.md"
            header = f"# {title}\n\n## {label}\n\n"
            documents[path] = header + text + "\n"
            kinds[path] = kind
            raw_units[path] = {
                "text": text,
                "heading": label,
                "offset": len(header.encode()),
            }
    if len(documents) > 1500:
        raise ValueError(
            "Selected full sources exceed the shared 1500-document budget; reduce --papers"
        )
    cases, excluded = [], []
    for identity in selected:
        paper = dataset[identity]
        local_paths = [path for path in documents if path.startswith(identity + "/")]
        for question in paper["qas"]:
            annotations, gold = [], []
            for wrapper in question["answers"]:
                answer = wrapper["answer"]
                evidence = []
                for unit in answer["evidence"]:
                    caption = (
                        unit.split(":", 1)[1].strip()
                        if unit.startswith("FLOAT SELECTED") and ":" in unit
                        else unit
                    )
                    paths = [
                        path
                        for path in local_paths
                        if raw_units[path]["text"].strip() == caption.strip()
                        or raw_units[path]["heading"].strip() == caption.strip()
                    ]
                    evidence.append(
                        {
                            "paths": paths,
                            "original_text": unit,
                            "kind": "figure_or_table"
                            if unit.startswith("FLOAT SELECTED")
                            else "paragraph",
                        }
                    )
                spans = []
                for text in answer["extractive_spans"]:
                    matches = []
                    for path in sorted(
                        {path for unit in evidence for path in unit["paths"]}
                    ):
                        start = documents[path].find(text)
                        if start >= 0:
                            entry = {
                                "path": path,
                                "start": len(documents[path][:start].encode()),
                                "end": len(
                                    documents[path][: start + len(text)].encode()
                                ),
                                "text": text,
                            }
                            matches.append(entry)
                            gold.append(entry)
                    spans.append({"text": text, "occurrences": matches})
                annotations.append(
                    {
                        "unanswerable": answer["unanswerable"],
                        "extractive_spans": spans,
                        "free_form_answer": answer["free_form_answer"],
                        "yes_no": answer["yes_no"],
                        "evidence": evidence,
                        "highlighted_evidence": answer["highlighted_evidence"],
                        "annotation_id": wrapper["annotation_id"],
                    }
                )
            text = question["question"]
            if len((f'collection:"{identity}" ' + text).encode()) > 256:
                excluded.append(
                    {
                        "id": question["question_id"],
                        "question": text,
                        "reason": "original question plus the given-paper collection scope exceeds 256 UTF-8 bytes",
                    }
                )
                continue
            keyword, frequency = keyword_query(
                text, [documents[path] for path in local_paths]
            )
            cases.append(
                {
                    "id": question["question_id"],
                    "question": text,
                    "source": identity,
                    "expected": "insufficient"
                    if all(a["unanswerable"] for a in annotations)
                    else "supported",
                    "gold": gold,
                    "keyword_query": keyword,
                    "keyword_document_frequency_in_given_paper": frequency,
                    "original_author_search_query": question["search_query"],
                    "qasper_annotations": annotations,
                }
            )
    output.mkdir(parents=True, exist_ok=False)
    for path, text in documents.items():
        target = output / "corpus/qasper" / path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(text, encoding="utf-8")
        os.utime(target, (1_700_000_000, 1_700_000_000))
    provenance = {
        "dataset": "QASPER v0.3 development",
        "source": "https://allenai.org/data/qasper",
        "archive_url": "https://qasper-dataset.s3.us-west-2.amazonaws.com/qasper-train-dev-v0.3.tgz",
        "archive_sha256": ARCHIVE_SHA256,
        "dev_json_sha256": DEV_SHA256,
        "license": "CC BY 4.0",
        "license_url": "https://creativecommons.org/licenses/by/4.0/",
        "attribution": "Pradeep Dasigi, Kyle Lo, Iz Beltagy, Arman Cohan, Noah A. Smith, Matt Gardner. A Dataset of Information-Seeking Questions and Answers Anchored in Research Papers (2021).",
        "source_selection": {
            "seed": SEED,
            "algorithm": "Lowest SHA256(seed NUL original paper ID), no questions, answers or model outcomes used",
            "papers": selected,
        },
        "documents": len(documents),
        "questions": len(cases),
        "excluded_questions": excluded,
        "scope": "Original task supplies a paper with each question. All files of each paper become one genuine authorized root and one uniformly populated collection; no gold evidence chooses scope. Original question and every independent answer annotation retained. Paragraph text and figure/table captions are readable Markdown, with original title/section metadata. Figure/table pixels are not supplied, so caption evidence is reported separately and cannot establish visual/numerical understanding.",
        "keyword_policy": "One non-stopword question token with the lowest positive literal document frequency within the provided paper; ties prefer longer token then original position. Uses corpus/question only, never answer/evidence labels. Original author search_query retained separately; it was a paper-discovery query, not an evidence query.",
    }
    task = {
        "provenance": {"qasper": provenance},
        "documents": list(documents),
        "document_kinds": kinds,
        "groups": [
            {
                "name": "qasper",
                "roots": selected,
                "collect_sources": True,
                "cases": cases,
            }
        ],
    }
    (output / "task.json").write_text(
        json.dumps(task, ensure_ascii=False, indent=2) + "\n"
    )
    (output / "ATTRIBUTION.txt").write_text(
        provenance["attribution"]
        + "\n"
        + provenance["source"]
        + "\n"
        + provenance["license_url"]
        + "\n"
    )
    return provenance


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--papers", type=int, default=8)
    args = parser.parse_args()
    print(
        json.dumps(
            convert(args.archive, args.output, args.papers),
            ensure_ascii=False,
            indent=2,
        )
    )


if __name__ == "__main__":
    main()
