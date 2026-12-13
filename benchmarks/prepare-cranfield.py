#!/usr/bin/env python3
"""Convert an existing official Cranfield archive into a paired retrieval corpus.

Download cran.tar.gz separately from the University of Glasgow collection page.
The converter performs no network requests and never extracts archive paths.
"""

import argparse
import hashlib
import json
import os
import re
import tarfile
from pathlib import Path

ARCHIVE_SHA256 = "8c48a8412e4a7e6e0dd5af99c959f8d75fdf88135602adc1a56aa22770652d64"
SOURCE = "https://ir.dcs.gla.ac.uk/resources/test_collections/cran/"


def records(text):
    """Read original Cranfield fields while preserving their internal text."""
    result = []
    current = None
    field = None
    for line in text.splitlines(keepends=True):
        identifier = re.fullmatch(r"\.I (\d+)\s*", line)
        if identifier:
            if current is not None:
                result.append({key: value.strip() for key, value in current.items()})
            current = {"I": identifier[1]}
            field = "I"
        elif re.fullmatch(r"\.[TABW]\s*", line):
            if current is None:
                raise ValueError("Cranfield field appears before record ID")
            field = line[1]
            current[field] = ""
        elif current is not None:
            current[field] += line
        elif line.strip():
            raise ValueError("Unexpected content before first Cranfield record")
    if current is not None:
        result.append({key: value.strip() for key, value in current.items()})
    return result


def convert(archive, output):
    payload = archive.read_bytes()
    digest = hashlib.sha256(payload).hexdigest()
    if digest != ARCHIVE_SHA256:
        raise ValueError(
            "Archive SHA-256 differs from the reviewed official collection"
        )
    with tarfile.open(archive, "r:gz") as compressed:

        def read(name):
            member = compressed.getmember(name)
            if not member.isfile() or member.size > 4 * 1024 * 1024:
                raise ValueError(f"Invalid Cranfield archive member: {name}")
            return compressed.extractfile(member).read().decode("utf-8")

        documents = records(read("cran.all.1400"))
        topics = records(read("cran.qry"))
        judgments = read("cranqrel")
        readme = read("cranqrel.readme")
    if len(documents) != 1400 or len(topics) != 225:
        raise ValueError("Official Cranfield document/query counts differ")
    relevant = {str(index): [] for index in range(1, 226)}
    assessments = 0
    for line in judgments.splitlines():
        query, document, score = line.split()
        if query not in relevant or not 1 <= int(document) <= 1400:
            raise ValueError("Cranfield relevance judgment references an unknown ID")
        if int(score) > 0:
            relevant[query].append(f"documents/{int(document):04d}.md")
        assessments += 1
    if assessments != 1837:
        raise ValueError("Official Cranfield relevance judgment count differs")
    queries, excluded = [], []
    for ordinal, topic in enumerate(topics, 1):
        # The original .I values are sparse source numbers. The official qrels
        # address topics by sequence (also used by ir_datasets), starting at one.
        query = " ".join(topic["W"].split())
        entry = {"id": str(ordinal), "original_id": topic["I"], "query": query}
        if len(query.encode("utf-8")) > 256:
            excluded.append(
                {**entry, "reason": "exceeds both APIs' 256-byte query limit"}
            )
            continue
        queries.append(
            {
                **entry,
                "relevant": sorted(set(relevant[str(ordinal)])),
                "category": "shared relevance",
            }
        )
    if any(not query["relevant"] for query in queries):
        raise ValueError("Eligible Cranfield query lacks positive relevance judgments")
    output.mkdir(parents=True, exist_ok=False)
    corpus = output / "corpus"
    (corpus / "documents").mkdir(parents=True)
    paths = []
    for document in documents:
        relative = f"documents/{int(document['I']):04d}.md"
        title = " ".join(document["T"].split())
        body = f"# {title}\n\n{document['W']}\n"
        path = corpus / relative
        path.write_text(body, encoding="utf-8")
        # Cranfield supplies no document mtimes. Equal fixed mtimes avoid
        # fabricating a recency signal favoring either retrieval implementation.
        os.utime(path, (1_700_000_000, 1_700_000_000))
        paths.append(relative)
    specification = {
        "description": "Original Cranfield questions and independent expert relevance judgments. Binary relevance means original score > 0. All 1400 documents are present.",
        "provenance": {
            "dataset": "Cranfield 1400",
            "source": SOURCE,
            "archive_sha256": digest,
            "original_documents": 1400,
            "original_queries": 225,
            "original_assessments": assessments,
            "eligible_queries": len(queries),
            "excluded_queries": excluded,
            "query_id_mapping": "qrels address 1-based topic order, not original sparse .I IDs",
            "document_conversion": "Original title with line wraps joined, original abstract with internal line breaks retained, wrapped as UTF-8 Markdown. Author and bibliography excluded for both engines.",
            "query_conversion": "Whitespace folded to single ASCII spaces. Wording, punctuation and stop words preserved. Queries exceeding 256 UTF-8 bytes are excluded without truncation.",
            "mtimes": "All files fixed to 1700000000 because the source collection supplies no timestamps.",
            "judgments": "Original scores > 0 treated as relevant. Original -1 judgments excluded. No agent-authored relevance labels.",
        },
        "documents": paths,
        "queries": queries,
    }
    (output / "qrels.json").write_text(json.dumps(specification, indent=2) + "\n")
    (output / "cranqrel.readme").write_text(readme)
    return specification["provenance"]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    print(json.dumps(convert(args.archive, args.output), indent=2))


if __name__ == "__main__":
    main()
