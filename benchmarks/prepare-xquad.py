#!/usr/bin/env python3
"""Convert a downloaded official XQuAD JSON into paragraph retrieval judgments.

The converter performs no network requests. Source QA alignments identify the
answer-containing paragraph, while alternate relevant paragraphs remain unjudged.
"""

import argparse
import hashlib
import json
import os
from pathlib import Path

SOURCE = "https://github.com/google-deepmind/xquad"
LICENSE = "https://creativecommons.org/licenses/by-sa/4.0/"
SOURCE_SHA256 = {
    "zh": "691d0b3359bc6b8faa8de931dfdfe21d50a65861ae348e32a0d1a0190b0c8835",
    "en": "e4c57d1c9143aaa1c5d265ba5987a65f4e69528d2a98f29d6e75019b10344f29",
}


def paragraphs_and_questions(dataset):
    paragraphs, queries, excluded = [], [], []
    identities = set()
    for article in dataset["data"]:
        for paragraph in article["paragraphs"]:
            context = paragraph["context"]
            if not isinstance(context, str) or not context.strip():
                raise ValueError("XQuAD paragraph requires original context")
            relative = f"paragraphs/{len(paragraphs) + 1:04d}.md"
            paragraphs.append((relative, context))
            for question in paragraph["qas"]:
                identity = question["id"]
                if not isinstance(identity, str) or identity in identities:
                    raise ValueError("XQuAD question IDs must be distinct")
                identities.add(identity)
                text = question["question"]
                if not isinstance(text, str) or not text.strip():
                    raise ValueError("XQuAD question requires original text")
                answers = question["answers"]
                if not answers:
                    raise ValueError("XQuAD question requires answer alignment")
                for answer in answers:
                    start, answer_text = answer["answer_start"], answer["text"]
                    if (
                        not isinstance(start, int)
                        or start < 0
                        or not answer_text
                        or context[start : start + len(answer_text)] != answer_text
                    ):
                        raise ValueError(
                            f"Invalid original answer alignment: {identity}"
                        )
                entry = {"id": identity, "query": text}
                if len(text.encode("utf-8")) > 256:
                    excluded.append(
                        {**entry, "reason": "exceeds both APIs' 256-byte query limit"}
                    )
                    continue
                queries.append(
                    {
                        **entry,
                        "relevant": [relative],
                        "category": "shared relevance",
                        "evidence": {relative: answers[0]["text"]},
                        "answer_alignments": answers,
                    }
                )
    return paragraphs, queries, excluded


def convert(source, output, language):
    payload = source.read_bytes()
    digest = hashlib.sha256(payload).hexdigest()
    if digest != SOURCE_SHA256[language]:
        raise ValueError("XQuAD source SHA-256 differs from the reviewed official file")
    paragraphs, queries, excluded = paragraphs_and_questions(json.loads(payload))
    if len(paragraphs) != 240 or len(queries) + len(excluded) != 1190:
        raise ValueError("Official XQuAD paragraph/question counts differ")
    output.mkdir(parents=True, exist_ok=False)
    corpus = output / "corpus"
    (corpus / "paragraphs").mkdir(parents=True)
    for relative, context in paragraphs:
        path = corpus / relative
        path.write_text(context + "\n", encoding="utf-8")
        os.utime(path, (1_700_000_000, 1_700_000_000))
    provenance = {
        "dataset": "XQuAD",
        "language": language,
        "source": SOURCE,
        "source_file": f"xquad.{language}.json",
        "source_sha256": digest,
        "license": "CC BY-SA 4.0",
        "license_url": LICENSE,
        "attribution": "Mikel Artetxe, Sebastian Ruder, Dani Yogatama. On the Cross-lingual Transferability of Monolingual Representations (2019).",
        "original_documents": 240,
        "original_queries": 1190,
        "eligible_queries": len(queries),
        "excluded_queries": excluded,
        "document_conversion": "Every original paragraph context followed by a newline in an opaque numbered Markdown file. Article titles omitted for all engines. No question or answer text added to documents.",
        "query_conversion": "Original question text retained without wording, punctuation or whitespace edits. Queries exceeding 256 UTF-8 bytes explicitly excluded.",
        "mtimes": "All files fixed to 1700000000 because the dataset supplies no document timestamps.",
        "judgments": "Single positive paragraph derived from each original human-translated QA answer alignment. Every answer offset is validated against original context. Other relevant paragraphs are unjudged. This is a QA-derived paragraph-retrieval evaluation, not the official extractive-QA task or a full relevance pool.",
        "selection": "All 240 paragraphs and all eligible original questions, with no document or query sampling.",
    }
    specification = {
        "description": "Original XQuAD questions with independently supplied answer-paragraph alignment. Full single-language collection.",
        "provenance": provenance,
        "documents": [relative for relative, _ in paragraphs],
        "queries": queries,
    }
    (output / "qrels.json").write_text(
        json.dumps(specification, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
    )
    (output / "ATTRIBUTION.txt").write_text(
        provenance["attribution"]
        + "\n"
        + SOURCE
        + "\n"
        + "Source contexts and translated questions licensed under CC BY-SA 4.0.\n"
        + LICENSE
        + "\nConversion described in qrels.json.\n",
        encoding="utf-8",
    )
    return provenance


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--language", choices=tuple(SOURCE_SHA256), default="zh")
    args = parser.parse_args()
    print(
        json.dumps(
            convert(args.source, args.output, args.language),
            ensure_ascii=False,
            indent=2,
        )
    )


if __name__ == "__main__":
    main()
