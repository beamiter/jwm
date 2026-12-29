#!/usr/bin/env python3
"""Check the packet fixture without a network namespace or a real socket."""
from pathlib import Path
import runpy
import struct
from types import SimpleNamespace
import unittest


fixture = runpy.run_path(str(Path(__file__).with_name('remote-packet-link.py')))
Link = fixture['Link']
PAIR = fixture['PAIR']


def packet(payload=b'', flags=0x10, reverse=False):
    ip = struct.pack('!BBHHHBBH8s', 0x45, 0, 40 + len(payload), 0, 0, 64, 6, 0, PAIR)
    ports = (80, 2000) if reverse else (2000, 80)
    tcp = struct.pack('!HHIIBBHHH', *ports, 0, 0, 0x50, flags, 4096, 0, 0)
    return ip + tcp + payload


def link(loss=0):
    return Link(SimpleNamespace(rtt=200, kbit=8, loss=loss, seed=1))


class PacketLinkTests(unittest.TestCase):
    def test_reflection_preserves_ports_and_payload(self):
        wire = link()
        syn = packet(flags=2)
        wire.enqueue(syn, 10)
        data = packet(b'example', reverse=True)
        wire.enqueue(data, 11)
        reflected = wire.queues[1][0][1]
        self.assertEqual(reflected[:12], data[:12])
        self.assertEqual(reflected[12:20], PAIR[4:] + PAIR[:4])
        self.assertEqual(reflected[20:], data[20:])

    def test_full_duplex_overlaps_propagation_but_serializes_bytes(self):
        wire = link()
        wire.enqueue(packet(flags=2), 0)
        wire.enqueue(packet(b'x' * 60), 1)
        wire.enqueue(packet(b'x' * 60), 1)
        wire.enqueue(packet(b'x' * 60, reverse=True), 1)
        self.assertAlmostEqual(wire.queues[0][1][0], 1.2)
        self.assertAlmostEqual(wire.queues[0][2][0], 1.3)
        self.assertAlmostEqual(wire.queues[1][0][0], 1.2)

    def test_loss_charges_bandwidth_but_excludes_handshake_ack_and_fin(self):
        wire = link(loss=50)
        wire.rng[0] = SimpleNamespace(random=lambda: .1)
        wire.enqueue(packet(flags=2), 0)
        wire.enqueue(packet(b'x' * 60), 1)
        wire.enqueue(packet(), 1)
        wire.enqueue(packet(flags=0x11), 1)
        self.assertEqual(wire.stats[0], dict(packets=4, data=1, dropped=1, bytes=220))
        self.assertEqual(len(wire.queues[0]), 3)
        self.assertAlmostEqual(wire.queues[0][-1][0], 1.28)

    def test_no_reflection_of_unrelated_packets(self):
        wire = link()
        wire.enqueue(b'', 0)
        wire.enqueue(packet(b'before syn'), 1)
        wire.enqueue(packet(flags=2).replace(PAIR, bytes(8)), 2)
        self.assertFalse(any(wire.queues))
        wire.enqueue(packet(flags=2), 3)
        with self.assertRaisesRegex(RuntimeError, 'one TCP session'):
            wire.enqueue(packet(flags=2).replace(struct.pack('!H', 2000), b'xx'), 4)


if __name__ == '__main__':
    unittest.main()
