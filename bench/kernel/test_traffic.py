import json
import os
from pathlib import Path
import platform
import tempfile
import tomllib
import unittest
from unittest.mock import patch

from baseline import config
from loopback import receiver
from test_managed import HEALTH_RULE, MANIFEST, SECRET, ports, run, unpack
import traffic


class WarmTraffic(unittest.TestCase):
    @patch('traffic.CHUNKS', 2)
    @patch('traffic.BURST', 3)
    def test_only_the_expected_source_can_complete_the_load(self):
        with receiver(b'D') as direct, receiver(b'A', direct.port, handler=traffic.Source) as node:
            row = traffic.load(node.port, direct.port)
            self.assertEqual(len(row['latency_ns']), 3)
            self.assertGreater(row['bulk_ns'], 0)
            self.assertEqual((node.connections, direct.connections), (4, 0))
            with self.assertRaises(EOFError):
                traffic.load(node.port, node.port)
            self.assertEqual(node.rejected, 1)
            with self.assertRaises(ValueError):
                traffic.listener({}, node.port)
            with self.assertRaises(OSError), receiver(b'A', direct.port, port=node.port):
                self.fail('active receiver replaced')
        with receiver(b'B', 80, handler=traffic.Source) as wrong:
            with self.assertRaisesRegex(ValueError, 'wrong route'):
                traffic.load(wrong.port, 80)
        with receiver(b'A', 80) as incomplete:
            with self.assertRaises(EOFError):
                traffic.load(incomplete.port, 80)

    @unittest.skipUnless(os.environ.get('ZEPHYR_RELEASE_DIR'), 'requires pinned Linux archive')
    def test_pinned_warm_traffic_tracks_the_owner_and_forbids_bypass(self):
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            binary = home / 'mihomo'
            pin = tomllib.loads(MANIFEST.read_text())['mihomo']
            asset = pin['assets']['linux-' + platform.machine()]
            unpack(Path(os.environ['ZEPHYR_RELEASE_DIR']) / asset['name'].format(ver=pin['version']),
                   asset, binary)
            mixed, control, node = ports(3)
            settings = json.loads(config(mixed, control, SECRET, [], 'A'))
            settings['mixed-port'] = settings.pop('socks-port')
            settings['proxies'] = [{'name': 'A', 'type': 'socks5', 'server': '127.0.0.1', 'port': node}]
            scenario = home / 'config.yaml'
            for target in ('A', 'DIRECT'):
                settings['rules'] = [HEALTH_RULE, 'MATCH,' + target]
                scenario.write_text(json.dumps(settings))
                with run(home, [binary, '-d', '.', '-f', 'config.yaml'], control, mixed) as process:
                    result = traffic.measure(Path('/proc') / str(process.pid), mixed, node, scenario, 1)
                    if target == 'DIRECT':
                        with self.assertRaisesRegex(ValueError, 'wrong route'):
                            list(result)
                        continue
                    header, row, totals = result
                    self.assertEqual(header['build'], header['kernel'])
                    self.assertEqual(header['bytes'], 128 * 2**20)
                    self.assertEqual(len(row['latency_ns']), 30)
                    self.assertGreater(totals['summary']['mib_s']['p95'], 0)
