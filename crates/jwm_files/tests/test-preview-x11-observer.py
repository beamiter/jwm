"""Verify RECORD byte order and the distinction between device and delivered events."""

import runpy
import struct
import sys
import unittest
from pathlib import Path


decode = runpy.run_path(str(Path(__file__).with_name("preview-x11-observer.py")))["decode"]
NATIVE = "<" if sys.byteorder == "little" else ">"
SWAPPED = ">" if NATIVE == "<" else "<"


class RecordDecoderTests(unittest.TestCase):
    def test_device_has_no_recipient_and_batched_keys_keep_order(self):
        records = bytearray()
        for index, code in enumerate((2, 3)):
            packet = bytearray(32)
            struct.pack_into(NATIVE + "BBHI", packet, 0, code, 65, 0, 9000 + index)
            struct.pack_into(NATIVE + "I", packet, 12, 0xFFFFFFFF)
            records += struct.pack(NATIVE + "I", 42 + index) + packet
        events = list(decode(records, False, 0, False))
        self.assertEqual([e["event"] for e in events], ["KeyPress", "KeyRelease"])
        self.assertEqual([e["server_ms"] for e in events], [42, 43])
        self.assertEqual([e["event_ms"] for e in events], [9000, 9001])
        for event in events:
            self.assertEqual(event["source"], "device")
            self.assertNotIn("window", event)

    def test_focus_request_reply_delivery_and_window_destruction(self):
        prefix = struct.pack(NATIVE + "I", 1234567)
        request = struct.pack(SWAPPED + "BBHII", 42, 2, 3, 0x456789, 0)
        event, = decode(prefix + request, True, 0x200000, True)
        self.assertEqual((event["source"], event["window"], event["server_ms"]),
                         ("request", 0x456789, 1234567))
        for code, fields, at, expected in [
                (1, (0x456789,), 8, "reply"), (2, (0x456789,), 12, "delivered"),
                (9, (0x456789,), 4, "delivered"), (17, (0x100, 0x456789), 4, "delivered")]:
            packet = bytearray(32)
            packet[0] = code
            struct.pack_into(SWAPPED + "I" * len(fields), packet, at, *fields)
            event, = decode(prefix + packet, False, 0x200000, True)
            self.assertEqual((event["source"], event["window"], event["client_base"]),
                             (expected, 0x456789, 0x200000))
            if code == 17:
                self.assertEqual(event["event_window"], 0x100)

    def test_incomplete_wire_element_is_never_a_receipt(self):
        with self.assertRaisesRegex(ValueError, "truncated RECORD element"):
            list(decode(bytes(35), False, 1, False))


if __name__ == "__main__":
    unittest.main()
