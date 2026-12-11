"""Validate original QA alignment and the declared Chinese reference tokenizer."""

import copy
import importlib.util
import unittest
from pathlib import Path


def load(name, filename):
    spec = importlib.util.spec_from_file_location(
        name, Path(__file__).with_name(filename)
    )
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


xquad = load("prepare_xquad", "prepare-xquad.py")
benchmark = load("knowledge_retrieval", "knowledge-retrieval.py")


class OriginalAlignmentTests(unittest.TestCase):
    def setUp(self):
        self.source = {
            "data": [
                {
                    "paragraphs": [
                        {
                            "context": "原始段落记载三次恢复。",
                            "qas": [
                                {
                                    "id": "one",
                                    "question": "  记录提到了多少次恢复？  ",
                                    "answers": [{"answer_start": 6, "text": "三次"}],
                                }
                            ],
                        }
                    ]
                }
            ]
        }

    def test_original_question_and_exact_paragraph_alignment_survive_conversion(self):
        paragraphs, queries, excluded = xquad.paragraphs_and_questions(self.source)
        self.assertEqual(paragraphs, [("paragraphs/0001.md", "原始段落记载三次恢复。")])
        self.assertEqual(queries[0]["query"], "  记录提到了多少次恢复？  ")
        self.assertEqual(queries[0]["evidence"], {"paragraphs/0001.md": "三次"})
        self.assertEqual(excluded, [])

    def test_bad_source_answer_offsets_and_duplicate_ids_are_rejected(self):
        bad = copy.deepcopy(self.source)
        question = bad["data"][0]["paragraphs"][0]["qas"][0]
        question["answers"][0]["answer_start"] = 0
        with self.assertRaises(ValueError):
            xquad.paragraphs_and_questions(bad)
        duplicate = copy.deepcopy(self.source)
        duplicate["data"][0]["paragraphs"][0]["qas"].append(
            copy.deepcopy(duplicate["data"][0]["paragraphs"][0]["qas"][0])
        )
        with self.assertRaises(ValueError):
            xquad.paragraphs_and_questions(duplicate)

    def test_chinese_bigram_reference_preserves_query_and_counts_document_hit(self):
        self.assertEqual(
            benchmark.cjk_bigram_terms("恢复事务 SQL42"),
            ["恢复", "复事", "事务", "sql42"],
        )
        query = {
            "id": "one",
            "query": "数据库如何恢复事务？",
            "relevant": ["a.md"],
            "category": "shared relevance",
        }
        result = benchmark.bm25_reference(
            {
                "a.md": "写前日志可以恢复已提交事务。".encode(),
                "b.md": "显示器有物理像素。".encode(),
            },
            [query],
            "cjk-bigram",
        )
        self.assertEqual(result["metrics"]["mrr_at_5"], 1.0)
        self.assertEqual(result["rows"][0]["query"], query["query"])

    def test_uneven_source_partition_preserves_every_original_path_once(self):
        paths = [f"documents/{number:04d}.md" for number in range(1400)]
        groups = benchmark.uneven_source_shards(paths, 3)
        self.assertEqual([len(group) for group in groups], [233, 467, 700])
        self.assertEqual(sorted(path for group in groups for path in group), paths)
        self.assertEqual(groups, benchmark.uneven_source_shards(list(reversed(paths)), 3))


if __name__ == "__main__":
    unittest.main()
