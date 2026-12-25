import socket
import unittest
from loopback import HOST, TIMEOUT, receiver, request, tunnel


class TrafficOracle(unittest.TestCase):
    def test_distinguishes_routes_and_detects_deliberate_bypass(self):
        with receiver(b'D') as direct, receiver(b'A', direct.port) as a, receiver(b'B', direct.port) as b:
            with tunnel(a.port, direct.port) as old:
                self.assertEqual(request(old), 'A')
                with tunnel(b.port, direct.port) as new:
                    self.assertEqual(request(new), 'B')
                self.assertEqual(request(old), 'A')
            self.assertEqual((direct.connections, a.connections, b.connections), (0, 1, 1))
            with socket.create_connection((HOST, direct.port), timeout=TIMEOUT) as wrong:
                self.assertEqual(request(wrong), 'D')
            self.assertEqual(direct.connections, 1)

    def test_wrong_destination_never_reaches_receiver(self):
        with receiver(b'D') as direct, receiver(b'A', direct.port) as a:
            with self.assertRaises(EOFError), tunnel(a.port, a.port):
                self.fail('wrong destination was accepted')
            self.assertEqual(a.rejected, 1)
            self.assertEqual(direct.connections, 0)
