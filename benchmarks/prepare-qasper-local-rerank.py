#!/usr/bin/env python3
"""Compare local passage reranking in a frozen shared PDF corpus.

The script scores question and excerpt pairs locally. It never reads the answer
annotations. Every selected excerpt is an interval in the original page text.
"""

import argparse
import importlib.util
from collections import defaultdict
import hashlib
import json
from pathlib import Path
import re
import sqlite3
import time

import onnxruntime as ort


STOP_WORDS = frozenset("""
    about after and are before being can could did does doing during each for
    from had has have how into its may more most much must none off once only
    onto out over per should some than that the their them then there these
    they this those through thus under use used using very was were what when
    where which while who why will with within without would yet
""".split())
DOCUMENTS = 8
PASSAGES_PER_DOCUMENT = 7
GLOBAL_CANDIDATES = 24
MAX_CONTEXT_BYTES = 4800
MAX_CONTEXT_PASSAGES = 6


def read(path):
    return json.loads(path.read_bytes())


def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def char_boundary(data, at):
    while at < len(data) and data[at] & 0xC0 == 0x80:
        at += 1
    return at


def page_windows(text):
    data = text.encode()
    for width, step in [(700, 350), (1050, 525)]:
        start = 0
        while start < len(data):
            end = min(start + width, len(data))
            end = char_boundary(data, end)
            if end < len(data):
                next_space = data.find(b" ", end, end + 65)
                if next_space != -1:
                    end = next_space
            if start:
                after_space = data.find(b" ", start, start + 56)
                if after_space != -1:
                    start = after_space + 1
            raw = data[start:end].decode()
            body = raw.strip()
            first = start + len(raw[:len(raw) - len(raw.lstrip())].encode())
            if len(body.encode()) >= 80:
                yield first, first + len(body.encode()), body
            if end == len(data):
                break
            start = char_boundary(data, start + step)


def passage(name, page, first, last, text):
    bounds = {"start": first, "end": last}
    return {
        "path": name,
        "part": {"pdf": {"page": page, "byte_range": bounds}},
        "range": bounds,
        "text": text,
    }


def index_pages(canonical):
    by_doc = defaultdict(list)
    pages = {}
    db = sqlite3.connect(":memory:")
    db.execute("CREATE VIRTUAL TABLE chunks USING fts5(text, tokenize='porter unicode61')")
    meta, batch = {}, []
    for doc in canonical:
        name = doc["file"].removesuffix(".pdf") + ".pdf"
        for item in doc["pages"]:
            page, text = item["physical_page"], item["text"]
            pages[name, page] = text.encode()
            for first, last, body in dict.fromkeys(page_windows(text)):
                rowid = len(meta) + 1
                meta[rowid] = passage(name, page, first, last, body)
                by_doc[name].append(rowid)
                batch.append((rowid, body))
    db.executemany("INSERT INTO chunks(rowid, text) VALUES (?, ?)", batch)
    return db, meta, by_doc, pages


def pdf_name(path):
    return Path(path).name


def key(candidate):
    part = candidate["part"]
    tag, location = next(iter(part.items()))
    bounds = location["byte_range"]
    return (
        pdf_name(candidate["path"]), tag, location.get("page"),
        location.get("table"), bounds["start"], bounds["end"],
    )


def shortlist(question, row, db, meta, by_doc):
    prior = [pdf_name(name) for name in row["retrieved_paths"][:DOCUMENTS]]
    terms = [
        word for word in dict.fromkeys(re.findall(r"[^\W_]+", question.casefold()))
        if len(word) >= 2 and word not in STOP_WORDS
    ]
    if not prior or not terms:
        return [], prior
    query = " OR ".join(f'"{term}"' for term in terms)
    result = db.execute(
        "SELECT rowid, bm25(chunks) FROM chunks WHERE chunks MATCH ? ORDER BY 2, 1",
        (query,),
    )
    eligible = [(rowid, bm25) for rowid, bm25 in result if meta[rowid]["path"] in prior]
    by_document = defaultdict(list)
    for rowid, _ in eligible:
        name = meta[rowid]["path"]
        if len(by_document[name]) < PASSAGES_PER_DOCUMENT:
            by_document[name].append(rowid)
    selected = [rowid for rowid, _ in eligible[:GLOBAL_CANDIDATES]]
    selected.extend(rowid for doc in prior for rowid in by_document[doc])
    for name in prior:
        if not by_document[name] and by_doc[name]:
            selected.append(by_doc[name][0])
    candidates = [meta[rowid] for rowid in dict.fromkeys(selected)]
    return list({key(item): item for item in candidates + row["prepared_passages"]}.values()), prior


def load_cross_encoder():
    path = Path(__file__).resolve().parents[1] / "scripts/jwm-evidence-reranker.py"
    spec = importlib.util.spec_from_file_location("jwm_evidence_reranker", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module.CrossEncoder


def overlaps(a, b):
    x, y = key(a), key(b)
    return x[:4] == y[:4] and max(x[4], y[4]) < min(x[5], y[5])


def pack(order):
    selected = []
    remaining = MAX_CONTEXT_BYTES
    for item in order:
        count = len(item["text"].encode())
        if count <= remaining and not any(overlaps(item, prior) for prior in selected):
            selected.append(item)
            remaining -= count
            if len(selected) >= MAX_CONTEXT_PASSAGES:
                break
    return selected


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for flag in ["baseline", "canonical", "model", "tokenizer", "output-prefix"]:
        parser.add_argument(f"--{flag}", required=True, type=Path)
    parser.add_argument("--threads", type=int, default=4)
    args = parser.parse_args()
    baseline, canonical = read(args.baseline), read(args.canonical)
    assert baseline["run"]["shared_corpus"]
    db, meta, by_doc, pages = index_pages(canonical)
    encoder = load_cross_encoder()(args.model, args.tokenizer, args.threads)
    by_policy = {"cross": [], "fused": []}
    diagnostic = []
    for row in baseline["rows"]:
        if row["mode"] != "lexical":
            continue
        start = time.perf_counter()
        original = row["prepared_passages"]
        has_table = any("pdf-table" in item["part"] for item in original)
        candidates, prior = shortlist(row["question"], row, db, meta, by_doc) if not has_table else ([], [])
        if candidates:
            scores = encoder.score(row["question"], candidates)
            pairs = list(zip(candidates, scores))
            priority = {name: index for index, name in enumerate(prior, 1)}
            pure = sorted(pairs, key=lambda pair: -pair[1])
            # Keep the original rank for comparisons within the uncertainty
            # band between similarly scored excerpts from different papers.
            fused = sorted(pairs, key=lambda pair: -(
                pair[1] + 1.5 / priority.get(pdf_name(pair[0]["path"]), DOCUMENTS + 1)
            ))
            choices = {"cross": pack([item for item, _ in pure]), "fused": pack([item for item, _ in fused])}
        else:
            pure = []
            choices = {policy: original for policy in by_policy}
        for policy, kept in choices.items():
            for item in kept:
                if "pdf" not in item["part"]:
                    continue
                loc = item["part"]["pdf"]
                first, last = loc["byte_range"]["start"], loc["byte_range"]["end"]
                assert pages[pdf_name(item["path"]), loc["page"]][first:last] == item["text"].encode()
            by_policy[policy].append({
                **row, "prepared_passages": kept,
                "reserve_source_id": None if candidates else row.get("reserve_source_id"),
            })
        elapsed = (time.perf_counter() - start) * 1000
        diagnostic.append({
            "id": row["id"], "candidates": len(candidates), "ranking_ms": elapsed,
            "retained_typed_table_context": has_table,
            "top_scored": [
                {**item, "score": score} for item, score in pure[:10]
            ],
        })
        print(f"{row['id']} candidates={len(candidates)} ranking_ms={elapsed:.1f}", flush=True)
    assert len(diagnostic) == len({row["id"] for row in baseline["rows"]})
    provenance = {
        "scope": "Exploratory local cross-encoder reranking on exact official PDF page bytes. No labels in candidate generation or ranking. Native typed table contexts are preserved.",
        "baseline_sha256": sha(args.baseline), "canonical_sha256": sha(args.canonical),
        "model_sha256": sha(args.model), "tokenizer_sha256": sha(args.tokenizer),
        "onnxruntime": ort.__version__, "ranker_threads": args.threads,
        "documents": DOCUMENTS, "passages_per_document": PASSAGES_PER_DOCUMENT,
        "global_candidates": GLOBAL_CANDIDATES,
    }
    for policy, rows in by_policy.items():
        receipt = {"rows": rows, "run": {**baseline["run"], "experimental_reranker": {
            **provenance, "policy": policy,
        }}}
        Path(f"{args.output_prefix}-{policy}.json").write_text(
            json.dumps(receipt, ensure_ascii=False, indent=2) + "\n"
        )
    Path(f"{args.output_prefix}-diagnostics.json").write_text(
        json.dumps({"provenance": provenance, "rows": diagnostic}, ensure_ascii=False, indent=2) + "\n"
    )


if __name__ == "__main__":
    main()
