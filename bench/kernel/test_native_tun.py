import socket
import struct
import unittest

from native_tun import ANSWERS, FAMILY, PORTS, exchange, receivers, summarize


TOKEN = bytes.fromhex('0123456789abcdef')


class NativeTun(unittest.TestCase):
    def test_exit_and_deliberate_bypass_are_distinguishable_on_the_wire(self):
        for route in ANSWERS:
            with self.subTest(route=route), receivers(TOKEN, route, {4: '127.0.0.1', 6: '::1'},
                                                      dict.fromkeys(PORTS, 0)) as (endpoints, counts):
                for v in FAMILY:
                    for kind in ('tcp', 'udp', 'stun'):
                        self.assertEqual(exchange(kind, v, endpoints[v, kind], TOKEN, 7), route)
                        self.assertEqual(counts[f'{kind}/{v}'], 1)
                    with socket.create_connection(endpoints[v, 'tcp'], timeout=1) as old:
                        for seq in range(3):
                            self.assertEqual(exchange('old', v, None, TOKEN, seq, old), route)
                    self.assertEqual(counts[f'old/{v}'], 3)
                    with socket.socket(FAMILY[v], socket.SOCK_DGRAM) as sock:
                        sock.settimeout(1)
                        sock.connect(endpoints[v, 'dns'])
                        for kind, name, family in [(1, 'A', 4), (28, 'AAAA', 6)]:
                            header = struct.pack('!6H', 7, 256, 1, 0, 0, 1)
                            question = b'\x140123456789ABCDEF-4-0\x04Test\0' + struct.pack('!HH', kind, 1)
                            request = header + question + bytes.fromhex('00002904d0000000000000')
                            sock.send(request.replace(b'ABCDEF', b'ABCDEE'))
                            sock.send(request)
                            expected = socket.inet_pton(FAMILY[family], ANSWERS[route][family])
                            response = sock.recv(512)
                            self.assertEqual(response[:12], struct.pack('!6H', 7, 0x8180, 1, 1, 0, 0))
                            self.assertEqual(response[12:12 + len(question)], question)
                            self.assertTrue(response.endswith(expected))
                            self.assertEqual(counts[f'{name}/{v}'], 1)
                self.assertEqual(sum(counts.values()), 16)

    def test_late_replies_do_not_fill_either_side_of_the_event(self):
        rows = [(1, 2, 2, 'exit'), (3, 5, 5, 'exit'), (6, 7, 7, 'bypass'),
                (8, 9, 9, 'denied'), (10, 14, 114, 'missing'), (15, 16, 116, 'exit')]
        report = summarize(rows, 4, 11, 'exit')
        self.assertEqual(report['replies'], dict(exit=3, bypass=1, denied=1, missing=1))
        self.assertEqual((report['before'], report['during'], report['after']), (1, 3, 1))
        self.assertEqual(report['max_reply_gap_ns'], 11)
        self.assertEqual(report['max_wall_gap_ns'], 111)
        self.assertEqual(report['first_reply_ns'], 12)
        self.assertEqual(report['recovery_ns'], 10)
        self.assertEqual(report['post_event_ns'], 5)

    def test_parallel_requests_are_measured_in_reply_order(self):
        rows = [(1, 2, 2, 'exit'), (5, 15, 15, 'exit'), (6, 7, 7, 'exit'), (16, 17, 17, 'exit')]
        report = summarize(rows, 4, 12, 'exit')
        self.assertEqual(report['first_reply_ns'], 3)
        self.assertEqual(report['max_reply_gap_ns'], 8)
        self.assertIsNone(report['recovery_ns'])

    def test_missing_flow_is_never_zero_gap_or_recovered(self):
        for rows in [[], [(1, 2, 2, 'missing')], [(1, 2, 2, 'exit'), (4, 5, 5, 'missing')]]:
            result = summarize(rows, 3, 6, 'exit')
            self.assertIsNone(result['max_reply_gap_ns'])
            self.assertIsNone(result['post_event_ns'])
            self.assertEqual(result['after'], 0)
