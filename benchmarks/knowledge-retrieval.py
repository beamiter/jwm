#!/usr/bin/env python3
"""Run identical offline queries through JWM and Training Studio's native APIs.

Usage: python3 benchmarks/knowledge-retrieval.py --studio /path/to/training-studio
Compilation is excluded from timings. Each run uses disposable isolated profiles.
"""

import argparse
import hashlib
import json
import math
import os
import platform
import re
import shutil
import sqlite3
import statistics
import subprocess
import tempfile
import time
from pathlib import Path


def revision(path):
    source_digest = hashlib.sha256()
    source_paths = subprocess.check_output(
        [
            "git",
            "-C",
            str(path),
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
            "--",
            "crates",
        ]
    ).split(b"\0")
    for relative in sorted(set(source_paths)):
        if not relative:
            continue
        source = path / os.fsdecode(relative)
        if (
            source.suffix not in (".rs", ".sql", ".toml", ".lock")
            or not source.is_file()
        ):
            continue
        source_digest.update(relative + b"\0" + source.read_bytes() + b"\0")
    return {
        "commit": subprocess.check_output(
            ["git", "-C", str(path), "rev-parse", "HEAD"], text=True
        ).strip(),
        "dirty": bool(
            subprocess.check_output(
                ["git", "-C", str(path), "status", "--porcelain"], text=True
            )
        ),
        "tracked_diff_sha256": hashlib.sha256(
            subprocess.check_output(
                ["git", "-C", str(path), "diff", "--binary", "HEAD"]
            )
        ).hexdigest(),
        "rust_sql_manifest_source_sha256": source_digest.hexdigest(),
    }


def load_corpus_judgments(corpus, qrels):
    specification = json.loads(qrels.read_text())
    documents = specification["documents"]
    queries = specification["queries"]
    if not documents or len(set(documents)) != len(documents) or not queries:
        raise ValueError("qrels require distinct documents and at least one query")
    contents = {}
    for relative in documents:
        path = Path(relative)
        if path.is_absolute() or ".." in path.parts or path.as_posix() != relative:
            raise ValueError(
                f"qrels document must be a normalized relative path: {relative}"
            )
        source = (corpus / path).resolve()
        if not source.is_relative_to(corpus.resolve()) or not source.is_file():
            raise ValueError(f"qrels document is unavailable inside corpus: {relative}")
        contents[relative] = source.read_bytes()
    identities = set()
    for query in queries:
        if not isinstance(query.get("id"), str) or query["id"] in identities:
            raise ValueError("qrels query IDs must be distinct strings")
        identities.add(query["id"])
        text = query.get("query")
        if not isinstance(text, str) or not text.strip() or len(text.encode()) > 256:
            raise ValueError(f"query must contain 1–256 UTF-8 bytes: {query['id']}")
        relevant = query.get("relevant")
        if (
            not isinstance(relevant, list)
            or not relevant
            or len(set(relevant)) != len(relevant)
        ):
            raise ValueError(
                f"query requires distinct relevant documents: {query['id']}"
            )
        if not set(relevant) <= set(documents):
            raise ValueError(f"relevant documents must belong to corpus: {query['id']}")
        if query.get("category") not in (
            "shared literal",
            "shared relevance",
            "capability",
        ):
            raise ValueError(f"unknown query category: {query['id']}")
        for relative, passage in query.get("evidence", {}).items():
            if (
                relative not in relevant
                or not passage
                or passage not in contents[relative].decode("utf-8")
            ):
                raise ValueError(
                    f"evidence passage is missing for {query['id']}: {relative}"
                )
    return contents, queries


def validate_receipt(
    result, queries, documents, endpoints=("jwm", "studio"), sample_count=7
):
    """Reject partial or corrupted probes before deriving comparison metrics."""
    rows = result.get("rows", [])
    if [row.get("id") for row in rows] != [query["id"] for query in queries]:
        raise ValueError(
            "probe receipt query order or coverage differs from requested qrels"
        )
    if not math.isfinite(result["jwm_indexing_ms"]) or result["jwm_indexing_ms"] < 0:
        raise ValueError("probe indexing duration is invalid")
    for row, query in zip(rows, queries):
        for key in ("query", "relevant", "category"):
            if row[key] != query[key]:
                raise ValueError(f"probe changed query specification: {query['id']}")
        for endpoint in endpoints:
            receipt = row[endpoint]
            samples = receipt["path_samples"]
            durations = receipt["latency_ms"]
            if (
                len(samples) != sample_count
                or len(durations) != sample_count
                or receipt["paths"] != samples[-1]
            ):
                raise ValueError(
                    f"probe sample count or final paths invalid: {query['id']} {endpoint}"
                )
            if any(not math.isfinite(value) or value < 0 for value in durations):
                raise ValueError(f"probe duration invalid: {query['id']} {endpoint}")
            first = receipt.get("first_query_ms")
            if first is not None and (not math.isfinite(first) or first < 0):
                raise ValueError(
                    f"probe first-query duration invalid: {query['id']} {endpoint}"
                )
            if any(
                len(paths) > 5 or not set(paths) <= set(documents) for paths in samples
            ):
                raise ValueError(
                    f"probe returned paths outside corpus or limit: {query['id']} {endpoint}"
                )


def summarize(rows, endpoint):
    samples = []
    for row in rows:
        relevant = set(row["relevant"])
        for paths in row[endpoint]["path_samples"]:
            unique = list(dict.fromkeys(paths))
            rank = next(
                (index + 1 for index, path in enumerate(unique) if path in relevant), 0
            )
            gain = sum(
                1 / math.log2(index + 2)
                for index, path in enumerate(unique)
                if path in relevant
            )
            ideal = sum(
                1 / math.log2(index + 2) for index in range(min(5, len(relevant)))
            )
            samples.append(
                (rank, len(set(unique) & relevant) / len(relevant), gain / ideal)
            )
    durations = sorted(value for row in rows for value in row[endpoint]["latency_ms"])
    return {
        "queries": len(rows),
        "query_samples": len(samples),
        "hit_at_5": sum(rank > 0 for rank, _, _ in samples) / len(samples),
        "mrr_at_5": sum(1 / rank if rank else 0 for rank, _, _ in samples)
        / len(samples),
        "recall_at_5": sum(recall for _, recall, _ in samples) / len(samples),
        "binary_ndcg_at_5": sum(ndcg for _, _, ndcg in samples) / len(samples),
        "median_query_ms": statistics.median(
            value for row in rows for value in row[endpoint]["latency_ms"]
        ),
        "p95_query_ms": durations[math.ceil(len(durations) * 0.95) - 1],
        "first_query_median_ms": statistics.median(
            row[endpoint]["first_query_ms"] for row in rows
        )
        if all("first_query_ms" in row[endpoint] for row in rows)
        else None,
    }


def cjk_bigram_terms(text):
    """CJK bigrams and Unicode words, without a dictionary or query labels."""
    terms = []
    for span in re.findall(r"[\u3400-\u9fff]+|[^\W_]+", text.lower(), flags=re.UNICODE):
        if all("\u3400" <= character <= "\u9fff" for character in span):
            terms.extend(
                span[index : index + 2] for index in range(max(1, len(span) - 1))
            )
        else:
            terms.append(span)
    return terms


def uneven_source_shards(documents, count):
    """Partition opaque paths independently of questions and relevance labels."""
    if not 1 <= count <= len(documents):
        raise ValueError("JWM source shard count exceeds available documents")
    ordered = sorted(
        documents, key=lambda path: (hashlib.sha256(path.encode()).digest(), path)
    )
    remaining = len(ordered) - count
    weights = count * (count + 1) // 2
    groups, offset, previous = [], 0, 0
    for index in range(count):
        cumulative = (index + 1) * (index + 2) // 2
        allocated = remaining * cumulative // weights
        size = 1 + allocated - previous
        groups.append(ordered[offset : offset + size])
        offset += size
        previous = allocated
    return groups


def bm25_reference(documents, queries, tokenizer="porter"):
    """Independent standard FTS5 BM25 baseline on the identical copied files."""
    database = sqlite3.connect(":memory:")
    sql_tokenizer = "porter unicode61" if tokenizer == "porter" else "unicode61"
    database.execute(
        f"CREATE VIRTUAL TABLE reference USING fts5(path UNINDEXED, text, tokenize='{sql_tokenizer}')"
    )
    start = time.perf_counter()
    database.executemany(
        "INSERT INTO reference(path, text) VALUES (?, ?)",
        (
            (
                name,
                body.decode("utf-8")
                if tokenizer == "porter"
                else " ".join(cjk_bigram_terms(body.decode("utf-8"))),
            )
            for name, body in documents.items()
        ),
    )
    database.commit()
    indexing_ms = (time.perf_counter() - start) * 1000
    result = []
    for query in queries:
        # All original query words participate. Porter stemming and disjunctive
        # matching are FTS5's declared standard reference configuration.
        terms = (
            re.findall(r"[^\W_]+", query["query"], flags=re.UNICODE)
            if tokenizer == "porter"
            else cjk_bigram_terms(query["query"])
        )
        expression = " OR ".join('"' + term.replace('"', '""') + '"' for term in terms)
        times, samples = [], []
        for _ in range(8):
            start = time.perf_counter()
            paths = (
                [
                    row[0]
                    for row in database.execute(
                        "SELECT path FROM reference WHERE reference MATCH ? ORDER BY bm25(reference), path LIMIT 5",
                        (expression,),
                    )
                ]
                if expression
                else []
            )
            times.append((time.perf_counter() - start) * 1000)
            samples.append(paths)
        result.append(
            {
                **query,
                "bm25_reference": {
                    "paths": samples[-1],
                    "path_samples": samples[1:],
                    "latency_ms": times[1:],
                    "first_query_ms": times[0],
                },
            }
        )
    database.close()
    return {
        "implementation": (
            "Python sqlite3 FTS5 bm25, porter unicode61 tokenizer, OR of every original query word, no stopword removal, top 5"
            if tokenizer == "porter"
            else "Python sqlite3 FTS5 bm25, pretokenized overlapping CJK bigrams and Unicode words, unicode61 tokenizer, OR of all original question tokens, no stopword removal, top 5"
        ),
        "sqlite_version": sqlite3.sqlite_version,
        "indexing_ms": indexing_ms,
        "metrics": summarize(result, "bm25_reference"),
        "rows": result,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--studio", required=True, type=Path)
    parser.add_argument("--output", type=Path)
    parser.add_argument(
        "--bm25-reference",
        action="store_true",
        help="Also measure SQLite FTS5 BM25 on the identical corpus with original queries",
    )
    parser.add_argument(
        "--semantic-port",
        type=int,
        help="Opt in to production hybrid retrieval using the digest-pinned local-only Qwen model at this loopback Ollama port",
    )
    parser.add_argument(
        "--semantic-query-calls",
        type=int,
        choices=(1, 2),
        default=2,
        help="Production hybrid calls per original question, first-only or the default first plus warm repeat",
    )
    parser.add_argument(
        "--bm25-tokenizer",
        choices=("porter", "cjk-bigram"),
        default="porter",
        help="Independent reference tokenizer, Porter words by default or CJK bigrams and Unicode words",
    )
    parser.add_argument(
        "--jwm-source-shards",
        type=int,
        default=1,
        help="Split native lexical JWM attachments into 1–20 deterministic uneven sources, preserving every relative document path",
    )
    parser.add_argument(
        "--lockfile",
        type=Path,
        help="Reuse an existing Cargo lockfile, or save the resolved lockfile to this path",
    )
    parser.add_argument("--distractors", type=int, default=100)
    parser.add_argument(
        "--scenario", choices=("synthetic", "engineering"), default="synthetic"
    )
    parser.add_argument(
        "--corpus",
        type=Path,
        help="Source directory for explicitly listed qrels documents",
    )
    parser.add_argument(
        "--qrels",
        type=Path,
        help="Independent JSON document list and query relevance judgments",
    )
    args = parser.parse_args()
    if not 0 <= args.distractors <= 20_000:
        parser.error("--distractors must be between 0 and 20000")
    if args.semantic_port is not None and not 1 <= args.semantic_port <= 65535:
        parser.error("--semantic-port must be between 1 and 65535")
    if not 1 <= args.jwm_source_shards <= 20:
        parser.error("--jwm-source-shards must be between 1 and 20")
    if args.jwm_source_shards != 1 and args.semantic_port:
        parser.error(
            "--jwm-source-shards currently measures native lexical retrieval only"
        )
    if bool(args.corpus) != bool(args.qrels):
        parser.error("--corpus and --qrels must be supplied together")
    if args.corpus and args.scenario != "synthetic":
        parser.error("--corpus/--qrels selects the external scenario directly")
    repo = Path(__file__).resolve().parents[1]
    driver_sha256 = hashlib.sha256(Path(__file__).read_bytes()).hexdigest()
    probe_source = (repo / "benchmarks/knowledge_retrieval.rs").read_bytes()
    probe_sha256 = hashlib.sha256(probe_source).hexdigest()
    studio = args.studio.resolve()
    if not (studio / "crates/studio-core/Cargo.toml").is_file():
        parser.error("--studio must contain crates/studio-core/Cargo.toml")
    documents = {
        "reports/recovery.md": "# Storage recovery\nReplay the write ahead journal after an interrupted commit.\n",
        "reports/chinese.md": "# 恢复记录\n写前日志确保数据库崩溃后可以恢复事务。\n",
        "reports/dispersed.md": "# Cache maintenance\nInvalidate stale entries before the cache is reused.\n",
        "reports/identifiers.md": "# API\nThe function restore_checkpoint restores the latest checkpoint.\n",
        "reports/unicode.md": "# Unicode\nCafé naïve façade is the internationalization fixture.\n",
        "reports/contact.md": "# Contact constraint\nThe contact constraint solver enforces foot placement.\n",
        "src/solver.rs": "// diagnosticcode742 identifies the solver implementation.\nfn solve() {}\n",
        "logs/session.log": "diagnosticlog983 training failed because the GPU ran out of memory.\n",
    }
    cases = [
        ("literal", "write ahead journal", "reports/recovery.md", "shared literal"),
        ("chinese", "崩溃", "reports/chinese.md", "shared literal"),
        ("unicode", "Café naïve", "reports/unicode.md", "shared literal"),
        (
            "identifier",
            "restore_checkpoint",
            "reports/identifiers.md",
            "shared literal",
        ),
        ("terms", "invalidate cache", "reports/dispersed.md", "multi-term"),
        ("rank", "contact constraint", "reports/contact.md", "relevance ranking"),
        ("code", "diagnosticcode742", "src/solver.rs", "code coverage"),
        ("log", "diagnosticlog983", "logs/session.log", "log coverage"),
    ]
    queries = [
        {"id": identity, "query": query, "relevant": [relevant], "category": category}
        for identity, query, relevant, category in cases
    ]
    scenario = args.scenario
    qrels_path = None
    source_corpus = None
    if args.corpus:
        scenario = "external"
        source_corpus, qrels_path = args.corpus.resolve(), args.qrels.resolve()
    elif scenario == "engineering":
        source_corpus = repo
        qrels_path = repo / "benchmarks/fixtures/knowledge-engineering-qrels.json"
    if qrels_path:
        documents, queries = load_corpus_judgments(source_corpus, qrels_path)
    else:
        documents = {name: body.encode() for name, body in documents.items()}
        for number in range(args.distractors):
            documents[f"distractors/item-{number:05d}.md"] = (
                b"# Weekly index\nA passing mention of contact constraint in an unrelated inventory.\n"
            )
    corpus_manifest = []
    for name, body in documents.items():
        corpus_manifest.append(
            {
                "path": name,
                "bytes": len(body),
                "sha256": hashlib.sha256(body).hexdigest(),
            }
        )
    shards = uneven_source_shards(documents, args.jwm_source_shards)
    with tempfile.TemporaryDirectory(prefix="jwm-paired-knowledge-") as temporary:
        fixture = Path(temporary)
        corpus = fixture / "corpus"
        for number, (name, body) in enumerate(documents.items()):
            path = corpus / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(body)
            # Preserve actual report mtimes. Synthetic distractors are deliberately newer.
            if source_corpus:
                source_stat = (source_corpus / name).stat()
                os.utime(path, ns=(source_stat.st_atime_ns, source_stat.st_mtime_ns))
            else:
                timestamp = 1_700_000_000 + max(0, number - 7)
                os.utime(path, (timestamp, timestamp))
        if args.jwm_source_shards > 1:
            source_paths = []
            for index, names in enumerate(shards):
                source_path = fixture / f"jwm-source-shards/shard-{index:02d}"
                source_paths.append(str(source_path.relative_to(fixture)))
                for name in names:
                    target_path = source_path / name
                    target_path.parent.mkdir(parents=True, exist_ok=True)
                    shutil.copy2(corpus / name, target_path)
            (fixture / "jwm-sources.json").write_text(json.dumps(source_paths))
        (fixture / "queries.json").write_text(json.dumps(queries))
        # JSON quoted strings are valid TOML strings, including paths with spaces.
        manifest = fixture / "probe/Cargo.toml"
        manifest.parent.mkdir()
        (manifest.parent / "main.rs").write_bytes(probe_source)
        features = ["text-index"]
        if args.semantic_port:
            features.append("semantic-index")
        dependencies = {
            "jwm_knowledge": f"{{ path = {json.dumps(str(repo / 'crates/jwm_knowledge'))}, features = {json.dumps(features)} }}",
            "jwm_file_core": f"{{ path = {json.dumps(str(repo / 'crates/jwm_file_core'))} }}",
            "studio-core": f"{{ path = {json.dumps(str(studio / 'crates/studio-core'))} }}",
            "serde_json": '"1"',
        }
        manifest.write_text(
            '[package]\nname = "jwm-paired-knowledge-probe"\nversion = "0.0.0"\nedition = "2024"\n'
            '\n[workspace]\n\n[[bin]]\nname = "probe"\npath = '
            + json.dumps(str(manifest.parent / "main.rs"))
            + "\n\n[dependencies]\n"
            + "\n".join(f"{name} = {value}" for name, value in dependencies.items())
            + "\n"
            + "\n[features]\nsemantic = []\n"
        )
        target = repo / "target/knowledge-retrieval"
        build = [
            "cargo",
            "build",
            "--release",
            "--manifest-path",
            str(manifest),
            "--target-dir",
            str(target),
        ]
        if args.lockfile and args.lockfile.exists():
            shutil.copyfile(args.lockfile, manifest.parent / "Cargo.lock")
            build.append("--locked")
        if args.semantic_port:
            build.extend(("--features", "semantic"))
        sources_before_build = {"jwm": revision(repo), "studio": revision(studio)}
        subprocess.run(build, check=True)
        sources_after_build = {"jwm": revision(repo), "studio": revision(studio)}
        executable = fixture / "measured-probe"
        shutil.copy2(target / "release/probe", executable)
        executable_sha256 = hashlib.sha256(executable.read_bytes()).hexdigest()
        if args.lockfile and not args.lockfile.exists():
            shutil.copyfile(manifest.parent / "Cargo.lock", args.lockfile)
        dependency_lock_sha256 = hashlib.sha256(
            (manifest.parent / "Cargo.lock").read_bytes()
        ).hexdigest()
        command = [str(executable), str(fixture)]
        if args.semantic_port:
            command.extend((str(args.semantic_port), str(args.semantic_query_calls)))
        result = json.loads(subprocess.check_output(command, text=True))
    validate_receipt(result, queries, documents)
    result.update(
        {
            "schema": 3,
            "scenario": scenario,
            "corpus_manifest": corpus_manifest,
            "qrels_sha256": hashlib.sha256(qrels_path.read_bytes()).hexdigest()
            if qrels_path
            else None,
            "provenance": json.loads(qrels_path.read_text()).get("provenance")
            if qrels_path
            else None,
            "jwm": sources_after_build["jwm"],
            "studio": sources_after_build["studio"],
            "build_source_states": {
                "before": sources_before_build,
                "after": sources_after_build,
                "checkout_state_unchanged_during_build": sources_before_build
                == sources_after_build,
                "rust_sql_manifest_sources_unchanged_during_build": all(
                    sources_before_build[name]["rust_sql_manifest_source_sha256"]
                    == sources_after_build[name]["rust_sql_manifest_source_sha256"]
                    for name in ("jwm", "studio")
                ),
            },
            "source_states_after_measurement": {
                "jwm": revision(repo),
                "studio": revision(studio),
            },
            "executable_sha256": executable_sha256,
            "rustc": subprocess.check_output(["rustc", "--version"], text=True).strip(),
            "dependency_lock_sha256": dependency_lock_sha256,
            "driver_sha256": driver_sha256,
            "probe_sha256": probe_sha256,
            "environment": {
                "platform": platform.platform(),
                "cpu_count": os.cpu_count(),
            },
            "corpus_documents": len(documents),
            "jwm_source_partition": {
                "sources": args.jwm_source_shards,
                "counts": [len(shard) for shard in shards],
                "method": "One attachment"
                if args.jwm_source_shards == 1
                else "SHA-256 path ordering, uneven source weights 1..N with at least one file per source; original relative paths and bytes retained. Studio retains the identical combined corpus.",
                "assignments_sha256": hashlib.sha256(
                    json.dumps(shards).encode()
                ).hexdigest(),
            },
            "measurement": "native library APIs, offline lexical search, warm queries, 7 alternating samples, limit 5",
            "first_query_measurement": "First API submission of each query after JWM index build and Studio profile setup. Filesystem caches are warm. JWM executes before Studio for these first submissions. Repeated measured calls alternate order.",
            "limits": "Offline lexical API measurements. Excludes UI rendering, remote sources, semantic models and PDF. Studio scans each query, JWM uses its explicitly timed prebuilt index. Synthetic capability cases have separate metrics. Repository judgments cover only the listed documents and information needs.",
        }
    )
    for row, query in zip(result["rows"], queries):
        row["evidence_diagnostics"] = [
            {
                "path": name,
                "bytes": len(documents[name]),
                "exact_query_byte_offset": documents[name].find(row["query"].encode()),
                "evidence_byte_offset": documents[name].find(
                    query.get("evidence", {}).get(name, "").encode()
                )
                if query.get("evidence", {}).get(name)
                else None,
            }
            for name in row["relevant"]
        ]
    for endpoint in ("jwm", "studio"):
        metrics = summarize(result["rows"], endpoint)
        groups = {
            "shared_literal": [
                row for row in result["rows"] if row["category"] == "shared literal"
            ],
            "shared_relevance": [
                row
                for row in result["rows"]
                if row["category"]
                in ("shared relevance", "multi-term", "relevance ranking")
            ],
            "capability": [
                row
                for row in result["rows"]
                if row["category"] in ("capability", "code coverage", "log coverage")
            ],
        }
        metrics["by_scope"] = {
            name: summarize(rows, endpoint) for name, rows in groups.items() if rows
        }
        metrics["queries_with_varying_paths"] = [
            row["id"]
            for row in result["rows"]
            if any(
                paths != row[endpoint]["paths"]
                for paths in row[endpoint]["path_samples"]
            )
        ]
        result[endpoint + "_metrics"] = metrics
    if args.bm25_reference:
        result["bm25_reference"] = bm25_reference(
            documents, queries, args.bm25_tokenizer
        )
    if args.semantic_port:
        semantic = result["semantic"]
        validate_receipt(
            {"jwm_indexing_ms": semantic["indexing_ms"], "rows": semantic["rows"]},
            queries,
            documents,
            ("semantic",),
            1,
        )
        semantic["metrics"] = summarize(semantic["rows"], "semantic")
        semantic["metrics"]["queries_with_first_to_warm_path_changes"] = (
            [
                row["id"]
                for row in semantic["rows"]
                if row["semantic"]["first_paths"] != row["semantic"]["paths"]
            ]
            if args.semantic_query_calls == 2
            else None
        )
    encoded = json.dumps(result, indent=2, ensure_ascii=False) + "\n"
    if args.output:
        args.output.write_text(encoded)
    print(encoded, end="")


if __name__ == "__main__":
    main()
