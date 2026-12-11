"""Receipt and scoring regressions for the native paired retrieval benchmark."""

import copy
import importlib.util
import json
import tempfile
import unittest
from pathlib import Path

SPEC = importlib.util.spec_from_file_location(
    "knowledge_retrieval", Path(__file__).with_name("knowledge-retrieval.py")
)
benchmark = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(benchmark)
CRANFIELD_SPEC = importlib.util.spec_from_file_location(
    "prepare_cranfield", Path(__file__).with_name("prepare-cranfield.py")
)
cranfield = importlib.util.module_from_spec(CRANFIELD_SPEC)
CRANFIELD_SPEC.loader.exec_module(cranfield)


class ReceiptTests(unittest.TestCase):
    def setUp(self):
        self.query = {
            "id": "one",
            "query": "term",
            "relevant": ["a.md", "b.md"],
            "category": "shared literal",
        }
        endpoint = {
            "paths": ["a.md", "a.md"],
            "path_samples": [["a.md", "a.md"] for _ in range(7)],
            "latency_ms": [1.0] * 7,
            "first_query_ms": 2.0,
        }
        self.result = {
            "jwm_indexing_ms": 2.0,
            "rows": [
                {**self.query, "jwm": endpoint, "studio": copy.deepcopy(endpoint)}
            ],
        }

    def test_document_recall_counts_distinct_judged_documents(self):
        benchmark.validate_receipt(self.result, [self.query], ["a.md", "b.md"])
        score = benchmark.summarize(self.result["rows"], "studio")
        self.assertEqual(score["hit_at_5"], 1.0)
        self.assertEqual(score["recall_at_5"], 0.5)
        self.assertEqual(score["mrr_at_5"], 1.0)
        self.assertAlmostEqual(
            score["binary_ndcg_at_5"], 1 / (1 + 1 / 1.584962500721156)
        )
        self.assertEqual(score["first_query_median_ms"], 2.0)

    def test_incomplete_or_corrupt_receipts_are_rejected(self):
        corruptions = [
            lambda r: r["rows"].clear(),
            lambda r: r["rows"][0]["jwm"]["latency_ms"].pop(),
            lambda r: r["rows"][0]["jwm"]["latency_ms"].__setitem__(0, float("nan")),
            lambda r: r["rows"][0]["jwm"].__setitem__("first_query_ms", float("nan")),
            lambda r: r["rows"][0]["jwm"]["path_samples"][0].append("../outside.md"),
            lambda r: r["rows"][0].__setitem__("query", "different query"),
        ]
        for corrupt in corruptions:
            with self.subTest(corruption=corrupt):
                result = copy.deepcopy(self.result)
                corrupt(result)
                with self.assertRaises(ValueError):
                    benchmark.validate_receipt(result, [self.query], ["a.md", "b.md"])

    def test_qrels_validate_provided_evidence_and_in_corpus_documents(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "a.md").write_text("actual engineering evidence")
            qrels = root / "qrels.json"
            query = {
                **self.query,
                "relevant": ["a.md"],
                "evidence": {"a.md": "engineering evidence"},
            }
            specification = {"documents": ["a.md"], "queries": [query]}
            qrels.write_text(json.dumps(specification))
            contents, queries = benchmark.load_corpus_judgments(root, qrels)
            self.assertIn("a.md", contents)
            self.assertEqual(queries[0]["id"], "one")
            query["evidence"]["a.md"] = "invented passage"
            qrels.write_text(json.dumps(specification))
            with self.assertRaises(ValueError):
                benchmark.load_corpus_judgments(root, qrels)
            specification["documents"] = ["../outside.md"]
            qrels.write_text(json.dumps(specification))
            with self.assertRaises(ValueError):
                benchmark.load_corpus_judgments(root, qrels)

    def test_independent_bm25_reference_preserves_original_information_need(self):
        documents = {
            "a.md": b"# Recovery\nA journal restores acknowledged writes after a crash.",
            "b.md": b"# Display\nThe monitor uses physical pixels.",
        }
        query = {
            **self.query,
            "query": "How does a journal restore writes after crashes?",
            "relevant": ["a.md"],
        }
        result = benchmark.bm25_reference(documents, [query])
        self.assertEqual(result["metrics"]["mrr_at_5"], 1.0)
        self.assertEqual(result["rows"][0]["query"], query["query"])
        self.assertEqual(len(result["rows"][0]["bm25_reference"]["path_samples"]), 7)

    def test_cranfield_parser_preserves_sparse_ids_and_field_boundaries(self):
        source = ".I 001\r\n.W\r\nfirst original question .\r\n.I 004\r\n.W\r\nsecond question .\r\n"
        records = cranfield.records(source)
        self.assertEqual([row["I"] for row in records], ["001", "004"])
        self.assertEqual(records[1]["W"], "second question .")
        with self.assertRaises(ValueError):
            cranfield.records(".W\nno record ID\n")

    def test_semantic_receipt_requires_one_sample_per_requested_query(self):
        endpoint = {
            "paths": ["b.md"],
            "path_samples": [["b.md"]],
            "latency_ms": [25.0],
            "first_query_ms": 30.0,
        }
        receipt = {
            "jwm_indexing_ms": 100.0,
            "rows": [{**self.query, "semantic": endpoint}],
        }
        benchmark.validate_receipt(
            receipt, [self.query], ["a.md", "b.md"], ("semantic",), 1
        )
        score = benchmark.summarize(receipt["rows"], "semantic")
        self.assertEqual(score["query_samples"], 1)
        self.assertEqual(score["p95_query_ms"], 25.0)
        self.assertEqual(score["recall_at_5"], 0.5)
        endpoint["path_samples"].clear()
        with self.assertRaises(ValueError):
            benchmark.validate_receipt(
                receipt, [self.query], ["a.md", "b.md"], ("semantic",), 1
            )


if __name__ == "__main__":
    unittest.main()
