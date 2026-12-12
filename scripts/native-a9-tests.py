#!/usr/bin/env python3
"""Fail-closed tests for macOS capture attribution."""
import importlib.util
import io
from unittest.mock import patch
from pathlib import Path
import unittest

spec = importlib.util.spec_from_file_location('a9', Path(__file__).with_name('native-mcp-a9.py'))
a9 = importlib.util.module_from_spec(spec)
spec.loader.exec_module(a9)


class CaptureTests(unittest.TestCase):
    def test_enumeration_classifies_instead_of_rejecting_all_tcp(self):
        addresses = {'ai.market': ['192.0.2.1']}
        for entry, fails in [
            ('TCP 127.0.0.1:111->13.226.220.23:80 (ESTABLISHED)', False),
            ('TCP 127.0.0.1:111->192.0.2.1:443 (ESTABLISHED)', True),
            ('TCP *:111 (LISTEN)', True), ('UDP *:111', True),
        ]:
            output = 'COMMAND PID USER FD TYPE DEVICE SIZE/OFF NODE NAME\nvectoraiz 42 user 1u IPv4 0 0 ' + entry
            with self.subTest(entry=entry), patch.object(a9, 'run', return_value=output):
                if fails:
                    with self.assertRaises(AssertionError):
                        a9.enumerate_sockets([42], addresses, io.StringIO())
                else:
                    a9.enumerate_sockets([42], addresses, io.StringIO())

    def test_macos_precapture_send_and_missing_send_mutation(self):
        packets = [
            f'101.0 (proc vectoraiz:42, out) IP 127.0.0.1.5556 > 127.0.0.1.5555: Flags [P.], length {len(a9.PRE_MESSAGE)}',
            '101.1 (proc vectoraiz:42, out) IP 127.0.0.1.5557 > 127.0.0.1.5555: Flags [S], length 0',
            f'101.2 (proc vectoraiz:42, out) IP 127.0.0.1.5557 > 127.0.0.1.5555: Flags [P.], length {len(a9.NEGATIVE_MESSAGE)}',
        ]
        def check(lines):
            a9.check_macos('\n'.join(lines), 42, [43], 5555, 5556, 5557, [100, 102], io.StringIO())
        check(packets)
        check(packets + ['101.3 (proc vectoraiz:42, in) IP 13.226.220.23.80 > 127.0.0.1.5558: Flags [P.], length 12'])
        with self.assertRaisesRegex(AssertionError, 'App made a network'):
            check(packets + ['101.3 (proc vectoraiz:42, out) IP 127.0.0.1.5558 > 13.226.220.23.80: Flags [P.], length 12 in,'])
        with self.assertRaisesRegex(AssertionError, 'unrecognised pktap'):
            check([line.replace(', out)', ', unknown)') for line in packets])
        with self.assertRaisesRegex(AssertionError, 'pre-capture send not attributed'):
            check(packets[1:])
        with self.assertRaisesRegex(AssertionError, 'App made a network'):
            check(packets + ['101.3 (proc vectoraiz:42, out) IP 127.0.0.1.5558 > 13.226.220.23.80: Flags [P.], length 12'])


if __name__ == '__main__':
    unittest.main(verbosity=2)
