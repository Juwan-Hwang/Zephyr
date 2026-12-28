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
from traffic_compare import compare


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


class LoadComparison(unittest.TestCase):
    def setUp(self):
        home = self.enterContext(tempfile.TemporaryDirectory())
        self.paths = [Path(home) / str(i) for i in range(4)]
        for index in range(4):
            self.window(index)

    def window(self, index, extra=0, slower=0, **changes):
        new = index % 2
        header = {'scenario': 'a' * 64, 'session': 'b' * 64, 'kernel': 'c' * 64,
                  'build': ('d' if new else 'e') * 64, 'rounds': 30, 'hz': 100,
                  'burst': 30, 'bytes': 128 * 2**20, **changes}

        def reading(tick):
            return {'at_ns': (100 * index + tick) * 10**9, 'members': 3,
                    'cpu_ticks': tick, 'rss_kib': 4096, 'pss_kib': 1024}

        rows = [{'round': i + 1, 'before': reading(i * 2), 'after': reading(i * 2 + 1),
                 'latency_ns': [100_000 + new * 300_000 + extra] * 30,
                 'bulk_ns': 97_000_000 + new * 3_000_000 + slower} for i in range(30)]
        summary = traffic.summarize(rows, 100)
        self.paths[index].write_text(''.join(json.dumps(item) + '\n'
                                             for item in [header, *rows, {'summary': summary}]))
        return rows

    def test_thresholds_are_inclusive_and_compare_equal_bytes(self):
        self.assertEqual(compare(self.paths)['warm_only'], 'within_limits')
        self.window(1, extra=1)
        self.assertEqual(compare(self.paths)['warm_only'], 'retest')
        self.window(3, slower=1)
        report = compare(self.paths)
        self.assertEqual(report['warm_only'], 'blocked')
        self.assertEqual([b['exceeded'] for b in report['batches']], [['request_p95'], ['throughput']])

    def test_unmatched_or_incomplete_load_is_not_evidence(self):
        with self.assertRaises(ValueError):
            compare(self.paths[:2] * 2)
        for change in ({'kernel': 'f' * 64}, {'rounds': 29}, {'bytes': 1024}, {'hz': True}):
            self.window(1, **change)
            with self.assertRaises(ValueError):
                compare(self.paths)
        rows = self.window(1)
        rows[0]['bulk_ns'] = 10**9
        with self.assertRaises(ValueError):
            traffic.summarize(rows, 100)
        rows[0]['latency_ns'].pop()
        with self.assertRaisesRegex(ValueError, 'invalid round'):
            traffic.summarize(rows, 100)
