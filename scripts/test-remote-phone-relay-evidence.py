#!/usr/bin/env python3
"""Test bounded failure evidence without a display or network."""
import errno
import json
from pathlib import Path
import runpy
import subprocess
import unittest
from unittest.mock import Mock, patch

driver = runpy.run_path(str(Path(__file__).with_name('test-remote-phone-relay.py')))
listener_state = driver['listener_state']
evidence = driver['connection_failure_evidence']
connect = driver['connect_with_failure_evidence']


class RelayConnectionEvidence(unittest.TestCase):
    def test_success_does_not_sample_failure_evidence(self):
        conn, describe = Mock(), Mock()
        connect(conn, describe)
        conn.connect.assert_called_once_with()
        describe.assert_not_called()

    def test_refusal_is_not_retried_or_replaced(self):
        original = ConnectionRefusedError(errno.ECONNREFUSED, 'private')
        for describe in [Mock(return_value={'listener': 'absent'}), Mock(side_effect=RuntimeError)]:
            conn = Mock(connect=Mock(side_effect=original))
            with patch('builtins.print') as print_mock, self.assertRaises(ConnectionRefusedError) as raised:
                connect(conn, describe)
            self.assertIs(raised.exception, original)
            conn.connect.assert_called_once_with()
            describe.assert_called_once_with(original)
            if describe.side_effect:
                print_mock.assert_not_called()
            else:
                print_mock.assert_called_once_with(
                    'PHONE_RELAY_CONNECT_FAILURE {"listener": "absent"}', flush=True)

    def test_exact_listener_uses_only_scoped_query(self):
        result = subprocess.CompletedProcess([], 0, 'LISTEN 0 128 127.0.0.2:43210 0.0.0.0:*\n', '')
        with patch('subprocess.run', return_value=result) as run:
            self.assertEqual(listener_state(['nsenter', '-t', '123', '-n', '--'],
                                            '127.0.0.2', 43210), 'present')
        run.assert_called_once_with(
            ['nsenter', '-t', '123', '-n', '--', 'ss', '-H', '-ltn', 'sport = :43210'],
            capture_output=True, text=True, timeout=1)

    def test_absent_wildcard_and_failed_probes_are_distinct(self):
        for stdout, code, expected in [
            ('LISTEN 0 128 127.0.0.1:43210 0.0.0.0:*\n', 0, 'absent'),
            ('LISTEN 0 128 0.0.0.0:43210 0.0.0.0:*\n', 0, 'wildcard'),
            ('', 0, 'absent'),
            ('', 1, 'unavailable'),
        ]:
            with self.subTest(expected=expected), patch(
                'subprocess.run', return_value=subprocess.CompletedProcess([], code, stdout, '')):
                self.assertEqual(listener_state([], '127.0.0.2', 43210), expected)
        for error in [FileNotFoundError(), subprocess.TimeoutExpired('ss', 1)]:
            with patch('subprocess.run', side_effect=error):
                self.assertEqual(listener_state([], '127.0.0.2', 43210), 'unavailable')

    def test_evidence_never_serializes_secret_error_or_child_details(self):
        host, relay, server = (Mock(poll=Mock(return_value=value)) for value in (1, None, None))
        result = subprocess.CompletedProcess([], 0, '', 'secret-stderr')
        with patch('subprocess.run', return_value=result):
            record = evidence(mode='control', netns=False,
                              error=ConnectionRefusedError(errno.ECONNREFUSED, 'secret-error'),
                              attempts=4, last_receipt={'operation': '/pair', 'status': 403},
                              host=host, service=relay, server=server, relay=[],
                              public='127.0.0.2', port=43210, fault_armed=False)
        self.assertEqual(record, {
            'mode': 'control', 'netns': False, 'error_type': 'ConnectionRefusedError',
            'errno': errno.ECONNREFUSED, 'connection_attempt': 4,
            'last_receipt': {'operation': '/pair', 'status': 403},
            'host_exit': 1, 'relay_exit': None, 'xserver_exit': None,
            'listener': 'absent', 'fault_armed': False,
        })
        self.assertNotIn('secret', json.dumps(record))
        for process in (host, relay, server):
            process.poll.assert_called_once_with()
        with patch('subprocess.run', return_value=result):
            redacted = evidence(mode='control', netns=False, error=OSError(111),
                                attempts=4, last_receipt={'operation': 'secret', 'status': 'secret',
                                                          'body': 'secret'},
                                host=host, service=relay, server=server, relay=[],
                                public='127.0.0.2', port=43210, fault_armed=False)
        self.assertEqual(redacted['last_receipt'], {'operation': 'other', 'status': None})
        self.assertNotIn('secret', json.dumps(redacted))


if __name__ == '__main__':
    unittest.main()
