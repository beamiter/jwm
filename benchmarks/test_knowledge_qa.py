"""Independent sampling, UTF-8 answer alignment and end-to-end outcome scoring."""

import base64
import copy
import http.server
import importlib.util
import json
import tempfile
import threading
import unittest
import urllib.request
from pathlib import Path

SPEC = importlib.util.spec_from_file_location(
    "knowledge_qa", Path(__file__).with_name("knowledge-qa.py")
)
qa = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(qa)


class GroundedQaTests(unittest.TestCase):
    def row(self):
        return {
            "expected": "supported",
            "gold": [{"path": "a.md", "start": 8, "end": 14, "text": "三次"}],
            "retrieved_paths": ["a.md"],
            "prepared_passages": [
                {"path": "a.md", "range": {"start": 0, "end": 20}, "text": "source"}
            ],
            "status": "supported",
            "claims": [
                {
                    "text": "三次",
                    "citations": [
                        {
                            "path": "a.md",
                            "range": {"start": 8, "end": 14},
                            "verified": True,
                        }
                    ],
                }
            ],
        }

    def test_selection_uses_only_seed_language_and_id(self):
        document = {
            "queries": [
                {
                    "id": str(i),
                    "query": f"Q{i}",
                    "answer_alignments": [{"text": str(i)}],
                }
                for i in range(100)
            ]
        }
        first = {q["id"] for q in qa.selected_questions(document, "en", 12)}
        changed = copy.deepcopy(document)
        changed["queries"].reverse()
        for query in changed["queries"]:
            query["query"] = "changed wording"
            query["answer_alignments"] = [{"text": "changed label"}]
        self.assertEqual(
            first, {q["id"] for q in qa.selected_questions(changed, "en", 12)}
        )
        self.assertNotEqual(
            first, {q["id"] for q in qa.selected_questions(document, "zh", 12)}
        )

    def test_original_character_offsets_become_exact_utf8_byte_ranges(self):
        context = "前文写着三次恢复。"
        item = qa.byte_gold(context, {"answer_start": 4, "text": "三次"}, "a.md")
        self.assertEqual((item["start"], item["end"]), (12, 18))
        with self.assertRaises(ValueError):
            qa.byte_gold(context, {"answer_start": 0, "text": "三次"}, "a.md")

    def test_correct_answer_requires_verified_citation_to_the_annotated_occurrence(
        self,
    ):
        row = self.row()
        self.assertTrue(qa.score_row(row)["correct"])
        citation = row["claims"][0]["citations"][0]
        citation["path"] = "other.md"
        self.assertFalse(qa.score_row(row)["correct"])
        citation["path"] = "a.md"
        citation["range"] = {"start": 20, "end": 26}
        self.assertFalse(qa.score_row(row)["correct"])
        citation["range"] = {"start": 8, "end": 14}
        citation["verified"] = False
        self.assertEqual(qa.score_row(row)["citation_verify_errors"], 1)
        self.assertFalse(qa.score_row(row)["correct"])

    def test_missing_retrieval_and_truncated_prepared_passages_are_distinct(self):
        row = self.row()
        row["claims"] = []
        row["status"] = "insufficient"
        row["retrieved_paths"] = []
        row["prepared_passages"] = []
        self.assertEqual(qa.score_row(row)["failure"], "retrieval_miss")
        row["retrieved_paths"] = ["a.md"]
        row["prepared_passages"] = [{"path": "a.md", "range": {"start": 0, "end": 7}}]
        self.assertEqual(qa.score_row(row)["failure"], "prepared_passage_omission")
        row["prepared_passages"][0]["range"]["end"] = 20
        self.assertEqual(
            qa.score_row(row)["failure"], "abstention_with_answer_evidence"
        )

    def test_grounded_wrong_answer_on_unanswerable_case_is_still_unsupported(self):
        row = self.row()
        row["expected"] = "insufficient"
        row["gold"] = []
        self.assertEqual(
            qa.score_row(row)["failure"], "unsupported_answer_on_unanswerable_case"
        )
        row["status"] = "insufficient"
        row["claims"] = []
        self.assertTrue(qa.score_row(row)["correct"])

    def test_verbatim_citation_drift_is_separate_from_format_error(self):
        row = self.row()
        row["status"] = "answer_error"
        row["claims"] = []
        row["error"] = "InvalidAnswer"
        row["generator_calls"] = [
            {
                "input_passages": [{"id": 1, "text": "exact original quotation"}],
                "output": '{"assessment":"supported","claims":[{"quote":"paraphrased answer","sources":[1]}]}',
            }
        ]
        self.assertEqual(qa.score_row(row)["failure"], "citation_error")
        row["generator_calls"][0]["output"] = "not JSON"
        self.assertEqual(qa.score_row(row)["failure"], "format_or_provider_error")

    def test_generation_observer_keeps_request_and_response_bytes_identical(self):
        observed = []
        response = b'{"response":"exact\\nquotation","done":true}\n'

        class Upstream(http.server.BaseHTTPRequestHandler):
            def do_POST(self):
                observed.append(self.rfile.read(int(self.headers["Content-Length"])))
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(response)))
                self.end_headers()
                self.wfile.write(response)

            def log_message(self, *args):
                pass

        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Upstream)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            with tempfile.TemporaryDirectory() as directory:
                trace = Path(directory) / "trace.jsonl"
                request = '{ "question": "原文  保留空格", "stream": false }\n'.encode()
                with (
                    qa.generation_trace(server.server_address[1], trace) as port,
                    urllib.request.urlopen(
                        urllib.request.Request(
                            f"http://127.0.0.1:{port}/api/generate",
                            data=request,
                            headers={"Content-Type": "application/json"},
                        ),
                        timeout=3,
                    ) as reply,
                ):
                    self.assertEqual(reply.read(), response)
                self.assertEqual(observed, [request])
                records = [json.loads(line) for line in trace.read_text().splitlines()]
                self.assertEqual(len(records), 2)
                self.assertEqual(
                    base64.b64decode(records[1]["request_base64"]), request
                )
                self.assertEqual(
                    base64.b64decode(records[1]["response_base64"]), response
                )
        finally:
            server.shutdown()
            server.server_close()
            thread.join(timeout=3)

    def test_paired_comparison_rejects_changed_judgments_and_preserves_degradations(
        self,
    ):
        old = {
            **self.row(),
            "group": "en",
            "id": "one",
            "mode": "hybrid",
            "question": "Independent original question",
        }
        new = copy.deepcopy(old)
        new["status"] = "insufficient"
        new["claims"] = []
        result = qa.compare_receipts({"rows": [old]}, {"rows": [new]})
        self.assertEqual(len(result["degraded"]), 1)
        self.assertFalse(result["degraded"][0]["prepared_passages_changed"])
        new["gold"][0]["text"] = "changed label"
        with self.assertRaises(ValueError):
            qa.compare_receipts({"rows": [old]}, {"rows": [new]})

    def test_multi_evidence_metric_rejects_an_alternate_single_paragraph_shortcut(self):
        row = {
            "qasper_annotations": [
                {
                    "unanswerable": False,
                    "evidence": [
                        {"paths": ["a.md"], "kind": "paragraph"},
                        {"paths": ["b.md"], "kind": "paragraph"},
                    ],
                    "extractive_spans": [],
                },
                {
                    "unanswerable": False,
                    "evidence": [{"paths": ["a.md"], "kind": "paragraph"}],
                    "extractive_spans": [],
                },
            ],
            "retrieved_paths": ["a.md"],
            "prepared_passages": [{"path": "a.md"}],
            "claims": [],
            "status": "no_model",
            "generation_skipped": True,
        }
        score = qa.score_qasper(row)
        self.assertEqual(score["evidence_recall_at_5"], 1.0)
        self.assertEqual(score["multi_evidence_recall_at_5"], 0.5)
        self.assertEqual(score["multi_prepared_evidence_recall"], 0.5)


if __name__ == "__main__":
    unittest.main()
