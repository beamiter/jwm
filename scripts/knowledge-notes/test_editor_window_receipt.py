from types import SimpleNamespace
from unittest import TestCase
from editor_window_receipt import reader_receipt
from exact_quote import character_range


class StubText:
    get_character_count = staticmethod(lambda node: len(node.text))
    get_text = staticmethod(lambda node, lo, hi: node.text[lo:hi])
    get_n_selections = staticmethod(lambda node: node.count)
    get_selection = staticmethod(lambda node, index: node.selection)
    get_attribute_run = staticmethod(lambda node, index, defaults: node.runs[index])


class OracleAdapterTests(TestCase):
    def setUp(self):
        body = "早🧪 decoy\n后 e\u0301 decoy\n"
        quote = "decoy"
        start = len(body[:body.rindex(quote)].encode("utf8"))
        self.fixture = dict(source_text=body, quote=quote, quote_byte_start=start)
        lo, hi = character_range(body, quote, start)
        self.a = SimpleNamespace(Text=StubText)
        self.text = SimpleNamespace(
            text=body, count=1, selection=SimpleNamespace(start_offset=lo, end_offset=hi),
            runs={body.index(quote): ({}, 0, lo), lo: ({"weight": "700", "underline": "single"}, lo, hi)},
        )
        self.node = SimpleNamespace(get_text_iface=lambda: self.text)

    def test_exact_reader_receipt(self):
        receipt = reader_receipt(self.a, [self.node], self.fixture)
        self.assertEqual(receipt.second_run, (self.text.selection.start_offset, self.text.selection.end_offset))

    def test_no_fallback_to_another_window(self):
        with self.assertRaisesRegex(ValueError, "expected one exact reader"):
            reader_receipt(self.a, [], self.fixture)

    def test_ambiguous_reader_rejected(self):
        with self.assertRaisesRegex(ValueError, "got 2"):
            reader_receipt(self.a, [self.node, self.node], self.fixture)

    def test_missing_selection_rejected(self):
        self.text.count = 0
        with self.assertRaisesRegex(ValueError, "one selected quote"):
            reader_receipt(self.a, [self.node], self.fixture)
