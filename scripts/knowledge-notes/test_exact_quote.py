from dataclasses import replace
import unittest
from exact_quote import Receipt, character_range, verify


class ReceiptTests(unittest.TestCase):
    body = "早🧪 decoy match\n后 e\u0301 keep match here\n"
    quote = "match"
    start = len(body[:body.rindex(quote)].encode("utf-8"))
    exact = character_range(body, quote, start)
    valid = Receipt(body, exact, {}, {"weight": "700", "underline": "single"}, exact)

    def assert_invalid(self, **change):
        with self.assertRaises(ValueError):
            verify(replace(self.valid, **change), self.body, self.quote, self.start)

    def test_multibyte_offsets_and_reversed_selection(self):
        self.assertNotEqual(self.start, self.exact[0])
        for selection in (self.exact, self.exact[::-1]):
            verify(replace(self.valid, selection=selection), self.body, self.quote, self.start)

    def test_first_occurrence_is_rejected(self):
        first = self.body.index(self.quote)
        self.assert_invalid(selection=(first, first + len(self.quote)))

    def test_utf8_byte_offsets_are_not_gtk_offsets(self):
        self.assert_invalid(selection=(self.start, self.start + len(self.quote)))

    def test_missing_underline(self):
        self.assert_invalid(second_style={"weight": "700"})

    def test_decoy_styled_as_excerpt(self):
        self.assert_invalid(first_style=dict(self.valid.second_style))

    def test_range_does_not_cover_quote(self):
        self.assert_invalid(second_run=(self.exact[0], self.exact[1] - 1))

    def test_overbroad_styling_is_not_exact(self):
        self.assert_invalid(second_run=(self.exact[0] - 1, self.exact[1]))

    def test_wrong_document(self):
        self.assert_invalid(text=self.body.replace("keep", "lose"))

    def test_invalid_seed(self):
        with self.assertRaises(ValueError):
            character_range(self.body, self.quote, self.start - 1)


if __name__ == "__main__":
    unittest.main()
