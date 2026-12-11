import importlib.util, unittest
from pathlib import Path

s = importlib.util.spec_from_file_location(
    "f", Path(__file__).with_name("score-qasper-answer-focus.py")
)
f = importlib.util.module_from_spec(s)
s.loader.exec_module(f)


class Focus(unittest.TestCase):
    def claim(self, quote, text):
        a = quote.encode().index(text.encode())
        return {
            "text": quote,
            "citations": [
                {
                    "quote": quote,
                    "verified": True,
                    "path": "paper.pdf",
                    "range": {"start": 100, "end": 100 + len(quote.encode())},
                    "part": {
                        "pdf": {"page": 1, "byte_range": {"start": 0, "end": 1000}}
                    },
                }
            ],
            "focus": {
                "text": text,
                "range_in_quote": {"start": a, "end": a + len(text.encode())},
                "verified": True,
                "path": "paper.pdf",
                "part": {"pdf": {"page": 1, "byte_range": {"start": 0, "end": 1000}}},
                "physical_range": {
                    "start": 100 + a,
                    "end": 100 + a + len(text.encode()),
                },
            },
        }

    def test_exact_subrange_preserves_source_offset(self):
        ok, err, c = f.validate_focus(
            self.claim("We used Reuters-8 dataset.", "Reuters-8")
        )
        self.assertTrue(ok)
        self.assertEqual(c["range"], {"start": 108, "end": 117})

    def test_word_and_utf8_fragments_rejected(self):
        self.assertFalse(f.validate_focus(self.claim("classification", "class"))[0])
        c = self.claim("µA", "µ")
        c["focus"]["range_in_quote"] = {"start": 1, "end": 2}
        self.assertFalse(f.validate_focus(c)[0])

    def test_scientific_fragments_rejected(self):
        for whole, part in [
            ("- 5", "5"),
            ("5 %", "5"),
            ("1.20", "1.2"),
            ("22,880", "22"),
            ("22,880", "880"),
            ("-.5", ".5"),
        ]:
            self.assertFalse(
                f.validate_focus(self.claim(whole, part))[0], (whole, part)
            )

    def test_parent_verification_required(self):
        c = self.claim("Metric BLEU.", "BLEU")
        c["citations"][0]["verified"] = False
        self.assertFalse(f.validate_focus(c)[0])

    def test_visible_projection_does_not_mutate_original(self):
        import copy

        r = {"claims": [self.claim("We used Reuters-8 dataset.", "Reuters-8")]}
        before = copy.deepcopy(r)
        visible, err, n = f.project_visible(r)
        self.assertEqual(r, before)
        self.assertEqual(visible["claims"][0]["text"], "Reuters-8")

    def test_focus_cannot_repair_bad_parent_claim(self):
        c = self.claim("We used Reuters-8.", "Reuters-8")
        c["text"] = "Paraphrased invented text"
        self.assertFalse(f.validate_focus(c)[0])

    def test_missing_parent_range_is_not_credited(self):
        c = self.claim("We used Reuters-8.", "Reuters-8")
        del c["citations"][0]["range"]
        self.assertFalse(f.validate_focus(c)[0])

    def test_focus_telemetry_must_match_verified_parent(self):
        import copy

        original = self.claim("We used Reuters-8.", "Reuters-8")
        for key, val in [
            ("verified", False),
            ("path", "other.pdf"),
            ("part", {"pdf": {"page": 2}}),
            ("physical_range", {"start": 0, "end": 9}),
        ]:
            c = copy.deepcopy(original)
            c["focus"][key] = val
            self.assertFalse(f.validate_focus(c)[0], key)

    def test_source_proof_does_not_claim_semantic_entailment(self):
        self.assertTrue(
            f.validate_focus(self.claim("It does not use labels.", "use labels"))[0]
        )  # separate semantic guard must reject polarity loss


if __name__ == "__main__":
    unittest.main()
