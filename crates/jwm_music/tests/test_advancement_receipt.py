import json
import unittest

from advancement_receipt import AdvancementReceipt, after_timeout


class Value:
    def __init__(self, value):
        self.value = value

    def unpack(self):
        return self.value

    def lookup_value(self, key, _signature):
        return self.value.get(key)


class ReceiptTests(unittest.TestCase):
    def test_bounded_observations_keep_first_and_last(self):
        receipt = AdvancementReceipt()
        for n in range(100):
            receipt.observe(10, n)
        report = receipt.report()
        self.assertEqual(report["observations"], 100)
        self.assertEqual([s["current"] for s in report["first"]], list(range(4)))
        self.assertEqual([s["current"] for s in report["last"]], list(range(88, 100)))

    def test_short_circuit_and_nonfinite_serializable(self):
        receipt = AdvancementReceipt()
        receipt.observe(1, None)
        receipt.observe(float("inf"), float("nan"))
        data = json.loads(json.dumps(receipt.report(), allow_nan=False))
        self.assertIsNone(data["first"][0]["current"])
        self.assertIsNone(data["last"][1]["maximum"])

    def test_post_deadline_errors_are_explicit_no_path_disclosed(self):
        calls = []
        def property_value(name):
            calls.append(name)
            if name == "PlaybackStatus":
                raise TimeoutError
            if name == "Position":
                return Value(123)
            return Value({"xesam:url": Value("file:///owned.wav"), "mpris:length": Value(10_000_000)})
        record = after_timeout(property_value, "file:///owned.wav")
        self.assertEqual(calls, ["PlaybackStatus", "Position", "Metadata"])
        self.assertEqual(record, {"PlaybackStatus_error": "TimeoutError", "Position": 123, "explicit_source": True, "length_us": 10_000_000})
        self.assertNotIn("owned.wav", json.dumps(record))


if __name__ == "__main__":
    unittest.main()
