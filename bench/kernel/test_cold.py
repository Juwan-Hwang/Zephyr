import json
import os
from pathlib import Path
import platform
import tempfile
import tomllib
import unittest
from unittest.mock import patch

from baseline import COLD_LIMIT_NS, config
from cold import measure
from cold_compare import compare, read_window
from loopback import receiver
from test_managed import MANIFEST, SECRET, ports, unpack


class ColdBudget(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.paths = [Path(tmp.name) / str(i) for i in range(4)]
        for index in range(4):
            self.window(index, 105 if index % 2 else 100)

    def window(self, index, duration, count=30):
        rows = []
        for n in range(1, count + 1):
            start = (index * 100 + n) * (COLD_LIMIT_NS + 2)
            elapsed = COLD_LIMIT_NS if n == count else duration if n == count - 1 else 50
            rows.append(dict(round=n, rounds=count, scenario='a'*64, session='b'*64, kernel='c'*64,
                             build='de'[index % 2]*64, hz=100, attempts=1, start_ns=start,
                             first_ns=start + elapsed, usage=dict(at_ns=start + elapsed + 1,
                             cpu_ticks=count - n, members=1 + n % 2, pss_kib=n, rss_kib=n + 10)))
        self.write(index, rows)
        return rows

    def write(self, index, rows):
        self.paths[index].write_text(''.join(json.dumps(row) + '\n' for row in rows))

    def test_exact_limit_one_retest_and_two_failures(self):
        result = compare(self.paths)
        self.assertEqual(result['cold_only'], 'within_limits')
        baseline = result['batches'][0]['baseline']
        self.assertEqual((baseline['p50_ns'], baseline['p95_ns']), (50, 100))
        self.assertEqual(baseline['sampled_rss_kib'], 40)
        self.window(1, 106)
        self.assertEqual(compare(self.paths)['cold_only'], 'retest')
        self.window(3, 106)
        self.assertEqual(compare(self.paths)['cold_only'], 'blocked')

    def test_failed_partial_or_inconsistent_trials_are_invalid(self):
        rows = self.window(0, 100, 31)
        for invalid in (rows[:-1], rows[:1] + rows, rows + [{'round': 32, 'failed': 'TimeoutError'}]):
            self.write(0, invalid)
            with self.assertRaises(ValueError):
                read_window(self.paths[0])
        for change in ({'hz': True}, {'attempts': 0}, {'round': True}, {'first_ns': 1},
                       {'usage': dict(rows[0]['usage'], pss_kib=0)}, {'session': 'f'*64},
                       {'first_ns': rows[0]['start_ns'] + COLD_LIMIT_NS + 1,
                        'usage': dict(rows[0]['usage'], at_ns=rows[1]['start_ns'] - 1)}):
            self.write(0, [dict(rows[0], **change), *rows[1:]])
            with self.subTest(change=change), self.assertRaises(ValueError):
                read_window(self.paths[0])

    def test_replayed_or_unmatched_windows_do_not_pass(self):
        with self.assertRaises(ValueError):
            compare(self.paths[:2] * 2)
        for key in ('scenario', 'session', 'kernel', 'build'):
            rows = self.window(3, 100)
            self.write(3, [dict(row, **{key: 'f'*64}) for row in rows])
            with self.subTest(key=key), self.assertRaises(ValueError):
                compare(self.paths)


class ColdLoad(unittest.TestCase):
    def test_existing_listener_cannot_answer_for_a_new_process(self):
        with receiver(b'D') as existing, patch('cold.subprocess.Popen') as spawn:
            with self.assertRaises(OSError):
                measure(['unused'], existing.port, 0, Path('unused'))
            spawn.assert_not_called()
            self.assertEqual(existing.connections, 0)

    @unittest.skipUnless(os.environ.get('ZEPHYR_RELEASE_DIR'), 'requires pinned Linux archive')
    def test_pinned_cold_first_response_belongs_to_the_new_process(self):
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            binary = home / 'mihomo'
            pin = tomllib.loads(MANIFEST.read_text())['mihomo']
            asset = pin['assets']['linux-' + platform.machine()]
            unpack(Path(os.environ['ZEPHYR_RELEASE_DIR']) / asset['name'].format(ver=pin['version']),
                   asset, binary)
            proxy, control, node = ports(3)
            settings = json.loads(config(proxy, control, SECRET, [], 'A'))
            settings['proxies'] = [{'name': 'A', 'type': 'socks5', 'server': '127.0.0.1', 'port': node}]
            scenario = home / 'config.yaml'
            scenario.write_text(json.dumps(settings))
            command = [binary, '-d', home, '-f', scenario]
            for _ in range(2):
                row = measure(command, proxy, node, scenario)
                self.assertEqual(row['kernel'], row['build'])
                self.assertLess(row['start_ns'], row['first_ns'])
                self.assertGreaterEqual(row['attempts'], 1)
                self.assertEqual(row['usage']['members'], 1)
