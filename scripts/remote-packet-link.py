#!/usr/bin/env python3
"""Run a local remote-control fixture on an isolated lossy TCP link.

The listener binds 192.0.2.1 and the client dials 192.0.2.2 at the same
port. Both run in a new Linux user and network namespace. No host interface
or external network is used. Requires unshare, ip and /dev/net/tun.
"""
import argparse
from collections import deque
import fcntl
import json
import os
from pathlib import Path
import random
import select
import signal
import socket
import struct
import subprocess
import sys
import time


LOCAL = '192.0.2.1'
PEER = '192.0.2.2'
PAIR = socket.inet_aton(LOCAL) + socket.inet_aton(PEER)
TUNSETIFF = 0x400454ca
IFF_TUN = 1
IFF_NO_PI = 0x1000


def retransmissions():
    lines = Path('/proc/net/snmp').read_text().splitlines()
    tcp = [row.split() for row in lines if row.startswith('Tcp:')]
    return int(tcp[1][tcp[0].index('RetransSegs')])


class Link:
    def __init__(self, args):
        self.propagation = args.rtt / 2000
        self.rate = args.kbit * 125
        self.loss = args.loss / 100
        self.rng = [random.Random(args.seed * 2 + i) for i in range(2)]
        self.queues = [deque(), deque()]
        self.free = [0., 0.]
        self.stats = [dict(packets=0, data=0, dropped=0, bytes=0) for _ in range(2)]
        self.client_port = None

    def enqueue(self, packet, now):
        if len(packet) < 40 or packet[0] != 0x45 or packet[9] != 6 or packet[12:20] != PAIR:
            return
        src, dst = struct.unpack_from('!HH', packet, 20)
        flags = packet[33]
        if self.client_port is None:
            if flags & 0x12 != 0x02:
                return
            self.client_port = src
        direction = int(src != self.client_port)
        if direction and dst != self.client_port:
            raise RuntimeError('only one TCP session is supported')
        stats = self.stats[direction]
        stats['packets'] += 1
        stats['bytes'] += len(packet)
        # Serialize every packet, even those lost after leaving the sender.
        self.free[direction] = max(now, self.free[direction]) + len(packet) / self.rate
        if len(packet) > 20 + ((packet[32] >> 4) * 4) and not flags & 0x07:
            stats['data'] += 1
            if self.rng[direction].random() < self.loss:
                stats['dropped'] += 1
                return
        # Swapping addresses preserves both the IP and TCP pseudo-header sums.
        reflected = packet[:12] + packet[16:20] + packet[12:16] + packet[20:]
        self.queues[direction].append((self.free[direction] + self.propagation, reflected))

    def forward(self, fd):
        timeout = .05
        for queue in self.queues:
            while queue:
                due, packet = queue[0]
                remaining = due - time.monotonic()
                if remaining > 0:
                    timeout = min(timeout, remaining)
                    break
                if os.write(fd, packet) != len(packet):
                    raise RuntimeError('short TUN packet write')
                queue.popleft()
        # Backpressure the local interface instead of buffering without limit.
        if sum(map(len, self.queues)) >= 8192:
            time.sleep(timeout)
        elif select.select([fd], [], [], timeout)[0]:
            self.enqueue(os.read(fd, 65536), time.monotonic())


def run(args, command):
    # Never configure an existing namespace, even if invoked as root.
    if socket.if_nameindex() != [(1, 'lo')]:
        raise RuntimeError('expected a fresh network namespace')
    with open('/dev/net/tun', 'r+b', buffering=0) as dev:
        fd = dev.fileno()
        fcntl.ioctl(fd, TUNSETIFF, struct.pack('16sH', b'jwmtest', IFF_TUN | IFF_NO_PI))
        subprocess.run(['ip', 'link', 'set', 'lo', 'up'], check=True)
        subprocess.run(['ip', 'addr', 'add', LOCAL + '/30', 'dev', 'jwmtest'], check=True)
        subprocess.run(['ip', 'link', 'set', 'jwmtest', 'up'], check=True)
        link = Link(args)
        start = retransmissions()
        child = subprocess.Popen(command, start_new_session=True,
                                 env=os.environ | {'JWM_TEST_PACKET_LINK': '1'})
        try:
            while child.poll() is None:
                link.forward(fd)
        finally:
            # Only signal the session we created, including grandchildren
            # left by an interrupted remote-control fixture.
            if child.poll() != 0:
                try:
                    os.killpg(child.pid, signal.SIGTERM)
                    child.wait(3)
                except (ProcessLookupError, subprocess.TimeoutExpired):
                    pass
                try:
                    os.killpg(child.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                child.wait()
            result = dict(rtt_ms=args.rtt, kbit_s=args.kbit, loss_percent=args.loss,
                          seed=args.seed, client_to_server=link.stats[0], server_to_client=link.stats[1],
                          retransmitted=retransmissions() - start, exit_code=child.returncode)
            if args.stats:
                args.stats.write_text(json.dumps(result, indent=2) + '\n')
            else:
                print(json.dumps(result), file=sys.stderr)
        return child.returncode


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--rtt', type=int, default=240, help='round-trip propagation in ms')
    parser.add_argument('--kbit', type=int, default=8000, help='per-direction rate in kbit/s')
    parser.add_argument('--loss', type=float, default=.2, help='percent TCP data packets lost')
    parser.add_argument('--seed', type=int, default=1)
    parser.add_argument('--stats', type=Path)
    parser.add_argument('command', nargs=argparse.REMAINDER)
    args = parser.parse_args()
    command = args.command[1:] if args.command[:1] == ['--'] else args.command
    if not command or not (0 <= args.rtt <= 2000 and 1 <= args.kbit <= 1000000 and 0 <= args.loss < 100):
        parser.error('expected a command, RTT 0..2000, rate 1..1000000 and loss in [0,100)')
    parent = os.environ.pop('_JWM_TEST_PARENT_NETNS', None)
    if parent is None:
        os.environ['_JWM_TEST_PARENT_NETNS'] = os.readlink('/proc/self/ns/net')
        os.execvp('unshare', ['unshare', '-Urn', sys.executable, *sys.argv])
    if parent == os.readlink('/proc/self/ns/net'):
        parser.error('network namespace isolation failed')
    signal.signal(signal.SIGTERM, lambda signum, frame: sys.exit(128 + signum))
    return run(args, command)


if __name__ == '__main__':
    sys.exit(main())
